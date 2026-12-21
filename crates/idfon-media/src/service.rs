use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use idfon_protocol::{MediaKind, MediaSession};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MediaServiceError {
    #[error("media session not found")]
    NotFound,
    #[error("media session is already stopped")]
    AlreadyStopped,
    #[error("media resource is already started")]
    AlreadyStarted,
    #[error("media resource is not started")]
    NotStarted,
}

#[derive(Clone)]
pub struct MediaSessionHandle {
    session: MediaSession,
    state: Arc<Mutex<SessionState>>,
    recording: Arc<Mutex<Option<LocalResource>>>,
    playback: Arc<Mutex<Option<LocalResource>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalResource {
    Recording,
    Playback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionState {
    Active,
    Stopped,
}

impl MediaSessionHandle {
    pub fn session(&self) -> &MediaSession {
        &self.session
    }

    pub fn is_active(&self) -> bool {
        *self.state.lock().expect("media session poisoned") == SessionState::Active
    }

    pub fn start_recording(&self) -> Result<(), MediaServiceError> {
        if !self.is_active() {
            return Err(MediaServiceError::AlreadyStopped);
        }
        let mut recording = self.recording.lock().expect("recording poisoned");
        if recording.is_some() {
            return Err(MediaServiceError::AlreadyStarted);
        }
        *recording = Some(LocalResource::Recording);
        Ok(())
    }

    pub fn stop_recording(&self) -> Result<(), MediaServiceError> {
        let mut recording = self.recording.lock().expect("recording poisoned");
        if recording.take().is_none() {
            return Err(MediaServiceError::NotStarted);
        }
        Ok(())
    }

    pub fn start_playback(&self) -> Result<(), MediaServiceError> {
        if !self.is_active() {
            return Err(MediaServiceError::AlreadyStopped);
        }
        let mut playback = self.playback.lock().expect("playback poisoned");
        if playback.is_some() {
            return Err(MediaServiceError::AlreadyStarted);
        }
        *playback = Some(LocalResource::Playback);
        Ok(())
    }

    pub fn stop_playback(&self) -> Result<(), MediaServiceError> {
        let mut playback = self.playback.lock().expect("playback poisoned");
        if playback.take().is_none() {
            return Err(MediaServiceError::NotStarted);
        }
        Ok(())
    }

    pub fn stop(&self) -> Result<(), MediaServiceError> {
        let mut state = self.state.lock().expect("media session poisoned");
        if *state == SessionState::Stopped {
            return Err(MediaServiceError::AlreadyStopped);
        }
        *state = SessionState::Stopped;
        let _ = self.recording.lock().expect("recording poisoned").take();
        let _ = self.playback.lock().expect("playback poisoned").take();
        Ok(())
    }
}

/// Owns logical media sessions and their current iroh-live resources.
#[derive(Clone, Default)]
pub struct MediaService {
    // carried-state: scope=call, ends=stop() (session.stop) and remove() (keep_sessions past MAX_SESSIONS)
    // drop the entry; the map drops with the daemon run
    sessions: Arc<Mutex<HashMap<String, MediaSessionHandle>>>,
}

impl MediaService {
    pub fn start(
        &self,
        session_id: impl Into<String>,
        identity: impl Into<String>,
        peer: impl Into<String>,
        kind: MediaKind,
        capability: idfon_protocol::Capability,
    ) -> MediaSessionHandle {
        let session = MediaSession {
            session_id: session_id.into(),
            identity: identity.into(),
            peer: peer.into(),
            conversation: None,
            kind,
            capability,
            active: true,
            created_at: "0".into(),
        };
        let handle = MediaSessionHandle {
            session,
            state: Arc::new(Mutex::new(SessionState::Active)),
            recording: Arc::new(Mutex::new(None)),
            playback: Arc::new(Mutex::new(None)),
        };
        self.sessions
            .lock()
            .expect("media service poisoned")
            .insert(handle.session.session_id.clone(), handle.clone());
        handle
    }

    pub fn get(&self, session_id: &str) -> Result<MediaSessionHandle, MediaServiceError> {
        self.sessions
            .lock()
            .expect("media service poisoned")
            .get(session_id)
            .cloned()
            .ok_or(MediaServiceError::NotFound)
    }

    /// Stops a session and forgets it: a stopped session holds nothing, and
    /// its entry used to stay until the daemon run ended. A handle a caller
    /// still holds reads as stopped.
    pub fn stop(&self, session_id: &str) -> Result<(), MediaServiceError> {
        let removed = self.sessions.lock().expect("media service poisoned").remove(session_id);
        removed.ok_or(MediaServiceError::NotFound)?.stop()
    }

    /// Forgets a session, stopped or not: stopped, and no longer held.
    pub fn remove(&self, session_id: &str) {
        let _ = self.stop(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_have_explicit_lifecycle() {
        let service = MediaService::default();
        let handle = service.start(
            "session-1",
            "default",
            "alice",
            MediaKind::LiveAudio,
            idfon_protocol::Capability::LiveAudioSubscribe,
        );
        assert!(handle.is_active());
        service.stop("session-1").unwrap();
        assert!(!handle.is_active());
        assert_eq!(service.stop("session-1"), Err(MediaServiceError::NotFound));
    }

    /// A stopped session is forgotten at once, not held until the daemon
    /// run ends; a handle stopped on its own is forgotten at the service's
    /// stop too.
    #[test]
    fn a_stopped_session_is_not_held() {
        let service = MediaService::default();
        let start = |id: &str| {
            service.start(
                id,
                "default",
                "alice",
                MediaKind::LiveAudio,
                idfon_protocol::Capability::LiveAudioSubscribe,
            )
        };
        start("session-3");
        assert!(service.get("session-3").is_ok());
        service.stop("session-3").unwrap();
        assert_eq!(service.get("session-3").err(), Some(MediaServiceError::NotFound));

        let handle = start("session-4");
        handle.stop().unwrap();
        assert_eq!(service.stop("session-4"), Err(MediaServiceError::AlreadyStopped));
        assert_eq!(service.get("session-4").err(), Some(MediaServiceError::NotFound));

        start("session-5");
        service.remove("session-5");
        assert_eq!(service.get("session-5").err(), Some(MediaServiceError::NotFound));
    }

    #[test]
    fn local_recording_and_playback_resources_are_explicit() {
        let service = MediaService::default();
        let handle = service.start(
            "session-2",
            "default",
            "alice",
            MediaKind::Recording,
            idfon_protocol::Capability::RecordingRetain,
        );
        handle.start_recording().unwrap();
        assert_eq!(handle.start_recording(), Err(MediaServiceError::AlreadyStarted));
        handle.stop_recording().unwrap();
        handle.start_playback().unwrap();
        handle.stop().unwrap();
        assert!(!handle.is_active());
        assert_eq!(handle.stop_playback(), Err(MediaServiceError::NotStarted));
    }
}
