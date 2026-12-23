//! Who may hold one of the gateway's connections, and how long a client may
//! take nothing of what we write to it.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv6Addr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep};

/// A client's address as per-client limits count it: an IPv4 address, or an
/// IPv6 address's /64 (one host can hold a whole /64).
pub fn client_key(client: IpAddr) -> IpAddr {
    match client.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
        v4 => v4,
    }
}

/// [`client_key`] of an address on the public internet; `None` for no
/// address or a loopback, private or link-local one. That is no client of its
/// own but this machine or whatever stands in front of the server (a proxy,
/// Docker's userland-proxy), and a limit on it would be one limit for
/// everybody.
pub fn public_source(client: Option<IpAddr>) -> Option<IpAddr> {
    let client = client?.to_canonical();
    let local = match client {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_unspecified(),
    };
    (!local).then(|| client_key(client))
}

/// How many connections there may be, and whose.
#[derive(Clone, Copy)]
pub(crate) struct Shares {
    /// Served at once.
    pub serving: usize,
    /// Accepted and waiting for one of those to end; the rest are refused.
    pub waiting: usize,
    /// Of both, what one public address may hold ([`public_source`]).
    pub per_client: usize,
    /// Served on top of `serving` for a connection that is not from a public
    /// address, so this machine's own health probe is answered however full
    /// the server is.
    pub local: usize,
}

/// Hands out the places in [`Shares`].
pub(crate) struct Places {
    serving: Arc<Semaphore>,
    waiting: Arc<Semaphore>,
    local: Arc<Semaphore>,
    per_client: usize,
    // carried-state: scope=connection, ends=an address's count goes down with each of its connections (Share::drop)
    // and its entry goes with the last
    clients: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

/// One accepted connection's place. Dropping it gives the place back.
pub(crate) struct Place {
    turn: Turn,
    _share: Option<Share>,
}

enum Turn {
    Now(OwnedSemaphorePermit),
    /// Not yet: the place in the queue, and what is waited for.
    Waits(OwnedSemaphorePermit, Arc<Semaphore>),
}

/// One connection of one address.
struct Share {
    source: IpAddr,
    // carried-state: scope=connection, ends=the same counts as Places::clients
    clients: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl Drop for Share {
    fn drop(&mut self) {
        let mut clients = self.clients.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(held) = clients.get_mut(&self.source) {
            *held -= 1;
            if *held == 0 {
                clients.remove(&self.source);
            }
        }
    }
}

impl Places {
    pub(crate) fn new(shares: Shares) -> Self {
        Self {
            serving: Arc::new(Semaphore::new(shares.serving)),
            waiting: Arc::new(Semaphore::new(shares.waiting)),
            local: Arc::new(Semaphore::new(shares.local)),
            per_client: shares.per_client,
            clients: Arc::default(),
        }
    }

    /// A place for a connection from `client`, or `None` when it is to be
    /// refused: its address holds its share, or the queue is full. Never
    /// waits, so the accept loop always gets to the next connection.
    pub(crate) fn take(&self, client: Option<IpAddr>) -> Option<Place> {
        let source = public_source(client);
        let share = match source {
            Some(source) => Some(self.share(source)?),
            None => None,
        };
        let now = self.serving.clone().try_acquire_owned().ok().or_else(|| {
            source
                .is_none()
                .then(|| self.local.clone().try_acquire_owned().ok())
                .flatten()
        });
        let turn = match now {
            Some(slot) => Turn::Now(slot),
            None => Turn::Waits(self.waiting.clone().try_acquire_owned().ok()?, self.serving.clone()),
        };
        Some(Place { turn, _share: share })
    }

    fn share(&self, source: IpAddr) -> Option<Share> {
        let mut clients = self.clients.lock().unwrap_or_else(|error| error.into_inner());
        let held = clients.entry(source).or_insert(0);
        if *held >= self.per_client {
            return None;
        }
        *held += 1;
        Some(Share {
            source,
            clients: Arc::clone(&self.clients),
        })
    }
}

impl Place {
    /// Resolves when the connection may be served, first come first served;
    /// the place is held until the answer is dropped.
    pub(crate) async fn turn(self) -> Place {
        let turn = match self.turn {
            Turn::Now(slot) => Turn::Now(slot),
            Turn::Waits(queued, serving) => match serving.clone().acquire_owned().await {
                Ok(slot) => Turn::Now(slot),
                // Unreachable: the semaphore is never closed.
                Err(_) => Turn::Waits(queued, serving),
            },
        };
        Place {
            turn,
            _share: self._share,
        }
    }
}

/// Closes a connection without a word and without leaving anything behind:
/// the client is reset, and what was still queued for it is freed at once.
pub(crate) fn reset(stream: &TcpStream) {
    let _ = stream.set_zero_linger();
}

/// A client's connection, ended when nothing we write gets anywhere for
/// `limit`. A connection holds a place and its answer's memory for as long as
/// it lives, and without this a client that stopped reading held both for
/// ever.
///
/// What counts is movement, not speed or total time. While a write waits for
/// room, every byte the client's machine acknowledges starts the time again,
/// so a large file over a bad network goes on for hours. A connection with
/// nothing to write (a long poll, a paced stream between two pieces) is never
/// timed.
pub(crate) struct Moving {
    stream: TcpStream,
    limit: Duration,
    /// Set while a write waits for room.
    waits: Option<Waits>,
}

struct Waits {
    /// The next look at the queue; a look is all that a client reading more
    /// slowly than the queue empties shows, since no write completes.
    look: Pin<Box<Sleep>>,
    queue: Queue,
}

/// What the client has not acknowledged yet, and when that last went down.
struct Queue {
    unacknowledged: Option<usize>,
    moved: Instant,
}

impl Queue {
    /// Notes the queue as it is `now`; how long it has not moved.
    fn still(&mut self, unacknowledged: Option<usize>, now: Instant) -> Duration {
        if matches!((unacknowledged, self.unacknowledged), (Some(left), Some(before)) if left < before) {
            self.moved = now;
        }
        self.unacknowledged = unacknowledged;
        now.duration_since(self.moved)
    }
}

impl Moving {
    pub(crate) fn new(stream: TcpStream, limit: Duration) -> Self {
        Self {
            stream,
            limit,
            waits: None,
        }
    }

    /// Passes a write's result on; one that waits too long becomes an error.
    fn written(&mut self, cx: &mut Context<'_>, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if result.is_ready() {
            self.waits = None;
            return result;
        }
        let every = self.limit / 4;
        let stream = &self.stream;
        let waits = self.waits.get_or_insert_with(|| Waits {
            look: Box::pin(tokio::time::sleep(every)),
            queue: Queue {
                unacknowledged: unacknowledged(stream),
                moved: Instant::now(),
            },
        });
        while waits.look.as_mut().poll(cx).is_ready() {
            let now = Instant::now();
            if waits.queue.still(unacknowledged(stream), now) >= self.limit {
                reset(stream);
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the client stopped reading",
                )));
            }
            waits.look.as_mut().reset(now + every);
        }
        Poll::Pending
    }
}

impl AsyncRead for Moving {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Moving {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.written(cx, result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.written(cx, result)
    }

    /// Passed on: with it hyper queues an answer's own bytes instead of a
    /// copy, so [`crate::IrohBackend::with_held_limit`] counts them until
    /// they are written.
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Bytes written to `stream` that the other machine has not acknowledged;
/// `None` where the system can't say (then only a completed write counts as
/// movement).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn unacknowledged(stream: &TcpStream) -> Option<usize> {
    use std::os::fd::AsRawFd as _;
    let mut bytes: libc::c_int = 0;
    // SAFETY: the descriptor is an open socket's, and TIOCOUTQ (a socket's
    // SIOCOUTQ) writes one int.
    let result = unsafe { libc::ioctl(stream.as_raw_fd(), libc::TIOCOUTQ, &mut bytes) };
    (result == 0).then_some(bytes).and_then(|bytes| bytes.try_into().ok())
}

#[cfg(target_vendor = "apple")]
fn unacknowledged(stream: &TcpStream) -> Option<usize> {
    use std::os::fd::AsRawFd as _;
    let mut bytes: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: the descriptor is an open socket's, and SO_NWRITE writes one
    // int, which is the size given.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NWRITE,
            std::ptr::addr_of_mut!(bytes).cast(),
            &mut size,
        )
    };
    (result == 0).then_some(bytes).and_then(|bytes| bytes.try_into().ok())
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn unacknowledged(_stream: &TcpStream) -> Option<usize> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(address: &str) -> Option<IpAddr> {
        Some(address.parse().unwrap())
    }

    #[test]
    fn a_client_is_an_ipv4_address_or_an_ipv6_64_and_never_a_local_one() {
        assert_eq!(public_source(ip("203.0.113.9")), ip("203.0.113.9"));
        assert_eq!(public_source(ip("::ffff:203.0.113.9")), ip("203.0.113.9"));
        assert_eq!(public_source(ip("2001:db8:1:2:ffff::9")), ip("2001:db8:1:2::"));
        for local in ["127.0.0.1", "172.18.0.1", "10.0.0.2", "::1", "fd00::1"] {
            assert_eq!(public_source(ip(local)), None, "{local}");
        }
        assert_eq!(public_source(None), None);
    }

    #[test]
    fn one_address_holds_only_its_share_and_gets_it_back() {
        let places = Places::new(Shares {
            serving: 8,
            waiting: 8,
            per_client: 2,
            local: 0,
        });
        let first = places.take(ip("2001:db8:1:2::1")).expect("a place");
        let _second = places.take(ip("2001:db8:1:2:ffff::9")).expect("a place");
        assert!(places.take(ip("2001:db8:1:2::3")).is_none(), "the /64 holds its share");
        assert!(places.take(ip("203.0.113.9")).is_some(), "another address is served");
        // Nothing is counted for what stands in front of the server.
        let local: Vec<_> = (0..5).map(|_| places.take(ip("172.18.0.1"))).collect();
        assert!(local.iter().all(Option::is_some));
        drop(first);
        assert!(
            places.take(ip("2001:db8:1:2::3")).is_some(),
            "a closed one gives it back"
        );
        drop((_second, local));
        assert!(
            places.clients.lock().unwrap().is_empty(),
            "nothing is kept for the gone"
        );
    }

    #[tokio::test]
    async fn past_the_places_some_wait_the_rest_are_refused_and_a_local_one_is_served() {
        let places = Places::new(Shares {
            serving: 1,
            waiting: 1,
            per_client: 8,
            local: 1,
        });
        let served = places.take(ip("203.0.113.1")).expect("a place").turn().await;
        let queued = places.take(ip("203.0.113.2")).expect("a place in the queue");
        assert!(places.take(ip("203.0.113.3")).is_none(), "the queue is full");
        assert!(
            !places.clients.lock().unwrap().contains_key(&ip("203.0.113.3").unwrap()),
            "a refused connection is not counted"
        );

        let probe = places.take(ip("127.0.0.1")).expect("the reserve");
        assert!(matches!(probe.turn, Turn::Now(_)), "served at once");

        let turn = tokio::spawn(queued.turn());
        tokio::task::yield_now().await;
        assert!(!turn.is_finished());
        drop(served);
        let served = tokio::time::timeout(Duration::from_secs(5), turn)
            .await
            .expect("its turn");
        assert!(matches!(served.unwrap().turn, Turn::Now(_)));
        assert_eq!(places.waiting.available_permits(), 1, "its place in the queue is free");
    }

    #[test]
    fn a_queue_that_goes_down_at_all_is_moving() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut queue = Queue {
            unacknowledged: Some(4_000_000),
            moved: start,
        };
        // A byte a look is slow, not stalled.
        for look in 1..=100 {
            assert_eq!(
                queue.still(Some(4_000_000 - look as usize), at(30 * look)),
                Duration::ZERO
            );
        }
        let last = at(3_000);
        assert_eq!(
            queue.still(Some(3_999_900), last + Duration::from_secs(30)).as_secs(),
            30
        );
        assert_eq!(
            queue.still(Some(3_999_900), last + Duration::from_secs(120)).as_secs(),
            120
        );
        // A system that can't say: only the time since the last write counts.
        let mut unknown = Queue {
            unacknowledged: None,
            moved: start,
        };
        assert_eq!(unknown.still(None, at(30)).as_secs(), 30);
    }
}
