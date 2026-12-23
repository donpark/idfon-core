//! End-of-turn by energy, for the engines whose provider has none of its own.

use anyhow::Result;

use crate::{AudioFormat, EndpointEvent, Endpointer};

/// Deterministic energy endpointing: speech starts on a loud frame and ends
/// after a sustained quiet tail. Mirrors the energy gate the call path already
/// uses (`|s16| > 300`).
pub(crate) struct EnergyEndpointer {
    format: AudioFormat,
    speaking: bool,
    quiet_frames: usize,
    threshold: i16,
}

const ENERGY_THRESHOLD: i16 = 300;
const ENDPOINT_QUIET_MS: usize = 800;

impl EnergyEndpointer {
    pub(crate) fn new(format: AudioFormat) -> Self {
        Self {
            format,
            speaking: false,
            quiet_frames: 0,
            threshold: ENERGY_THRESHOLD,
        }
    }

    fn frames(&self, samples: usize) -> usize {
        samples / self.format.channels.max(1) as usize
    }

    fn quiet_frames_for_endpoint(&self) -> usize {
        self.format.sample_rate as usize * ENDPOINT_QUIET_MS / 1000
    }
}

impl Endpointer for EnergyEndpointer {
    fn push(&mut self, pcm: &[i16]) -> Result<Option<EndpointEvent>> {
        if pcm.is_empty() {
            return Ok(None);
        }
        let loud = pcm.iter().any(|sample| sample.unsigned_abs() > self.threshold as u16);
        if loud {
            self.quiet_frames = 0;
            if !self.speaking {
                self.speaking = true;
                return Ok(Some(EndpointEvent::SpeechStarted));
            }
            return Ok(None);
        }
        if !self.speaking {
            return Ok(None);
        }
        self.quiet_frames += self.frames(pcm.len());
        if self.quiet_frames >= self.quiet_frames_for_endpoint() {
            self.speaking = false;
            self.quiet_frames = 0;
            return Ok(Some(EndpointEvent::SpeechEnded));
        }
        Ok(None)
    }

    fn reset(&mut self) {
        self.speaking = false;
        self.quiet_frames = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpointer_fires_on_speech_then_quiet_tail() {
        let mut endpointer = EnergyEndpointer::new(AudioFormat::PCM_24K_MONO);
        assert_eq!(
            endpointer.push(&[1_000; 480]).unwrap(),
            Some(EndpointEvent::SpeechStarted)
        );
        // 400 ms of silence is not yet end-of-turn.
        assert_eq!(endpointer.push(&[0; 9_600]).unwrap(), None);
        // Crossing 800 ms does.
        assert_eq!(endpointer.push(&[0; 9_600]).unwrap(), Some(EndpointEvent::SpeechEnded));
    }
}
