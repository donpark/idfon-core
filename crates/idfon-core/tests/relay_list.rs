//! From a DNS answer to the relays endpoints use, and to the next run
//! (`switches`, `relay_list`). One test: the list is the process's.

use std::{
    future::Future,
    net::{Ipv4Addr, Ipv6Addr},
    pin::Pin,
    sync::{Arc, Mutex},
};

use idfon_core::{relay::RelayConfig, relay_list, switches};
use iroh::{
    dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData},
    RelayMap, RelayMode, RelayUrl,
};

type Answer<T> = Pin<Box<dyn Future<Output = Result<BoxIter<T>, DnsError>> + Send>>;

#[derive(Debug, Clone, Copy)]
enum Dns {
    Says(&'static str),
    /// The name is there, without a TXT record.
    Empty,
    /// The name is not there (NXDOMAIN), as after its only record is deleted.
    NoName,
    /// Never answers.
    Silent,
}

/// DNS that says what the test puts here. No server: a real resolver asks
/// public ones when its own fails.
#[derive(Debug, Clone)]
struct FakeDns(Arc<Mutex<Dns>>);

impl Resolver for FakeDns {
    fn lookup_txt(&self, host: String) -> Answer<TxtRecordData> {
        assert_eq!(host, switches::HOST);
        let said = *self.0.lock().unwrap();
        Box::pin(async move {
            let text = match said {
                Dns::Says(text) => Some(text),
                Dns::Empty => None,
                Dns::NoName => return Err(n0_error::e!(DnsError::NxDomain)),
                Dns::Silent => std::future::pending().await,
            };
            let records = text.map(|text| TxtRecordData::from(vec![text.to_string()]));
            Ok(Box::new(records.into_iter()) as BoxIter<_>)
        })
    }

    fn lookup_ipv4(&self, _: String) -> Answer<Ipv4Addr> {
        unimplemented!()
    }

    fn lookup_ipv6(&self, _: String) -> Answer<Ipv6Addr> {
        unimplemented!()
    }

    fn clear_cache(&self) {}

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(self.clone())
    }
}

fn knows(map: &RelayMap, region: &str) -> bool {
    let url: RelayUrl = format!("https://{region}.relay.idfon.net").parse().unwrap();
    map.contains(&url)
}

#[tokio::test(start_paused = true)]
async fn an_answer_reaches_running_endpoints_and_the_next_run() {
    let dir = std::env::temp_dir().join(format!("idfon-relay-list-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("relays");
    let saved = || std::fs::read_to_string(&file).unwrap();
    // What a forged answer left behind.
    std::fs::write(&file, "aa").unwrap();
    relay_list::keep_in(file.clone());

    // The map an endpoint got when it was bound.
    let config = RelayConfig {
        urls: Some("idfon".into()),
        ..RelayConfig::default()
    };
    let Ok(RelayMode::Custom(bound)) = config.relay_mode() else {
        panic!("expected RelayMode::Custom");
    };
    assert!(knows(&bound, "aa") && !knows(&bound, "sjc"));

    let record = Arc::new(Mutex::new(Dns::Says("hevc=1 relays=icn,ewr,sjc")));
    let resolver = DnsResolver::custom(FakeDns(record.clone()));
    assert!(switches::ask(&resolver).await);
    assert!(switches::hevc());
    assert!(knows(&bound, "sjc"), "a copy of the map learns nothing");
    assert_eq!(saved(), "icn,ewr,sjc");

    *record.lock().unwrap() = Dns::Silent;
    assert!(!switches::ask(&resolver).await);
    assert!(switches::hevc() && knows(&bound, "sjc"));
    assert_eq!(saved(), "icn,ewr,sjc", "no answer changes nothing");

    // Deleting the record switches HEVC off, and must not take relays away.
    for deleted in [Dns::Empty, Dns::NoName] {
        assert!(switches::hevc());
        *record.lock().unwrap() = deleted;
        assert!(switches::ask(&resolver).await, "{deleted:?} is an answer");
        assert!(!switches::hevc(), "{deleted:?}");
        assert!(knows(&bound, "sjc"));
        assert_eq!(saved(), "icn,ewr,sjc", "{deleted:?}");
        *record.lock().unwrap() = Dns::Says("hevc=1 relays=icn,ewr,sjc");
        switches::ask(&resolver).await;
    }

    *record.lock().unwrap() = Dns::Says("hevc=1");
    assert!(switches::ask(&resolver).await);
    assert_eq!(saved(), "", "a record without relays= names none");
    std::fs::remove_dir_all(dir).unwrap();
}
