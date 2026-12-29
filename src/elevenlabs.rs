//! ElevenLabs Scribe as the final-pass recognizer (`DICTATE_FINAL=elevenlabs`).
//! Best accuracy in the 2026-12-28 bench (46 read-aloud clips: 3.2% WER vs
//! 5.5% for Cohere Transcribe 2.0 + LLM correction), at ~0.8 s per request.
//! The gain comes from the keyterms: without them it is no better than the
//! local model. Requests share a pooled `ureq::Agent` inside `dictate-daemon`
//! (used by both incremental pause passes and `dictate stop`) to avoid cold
//! DNS/TCP/TLS handshakes and TCP slow-start on large WAV uploads. The key is
//! `ELEVENLABS_API_KEY` from the environment or the private keys file.

use anyhow::{Context, Result};
use std::time::Duration;

use crate::config::Config;

pub const URL: &str = "https://api.elevenlabs.io/v1/speech-to-text";
pub const DEFAULT_MODEL: &str = "scribe_v3";
/// Characters per keyterm the API accepts.
const MAX_TERM_CHARS: usize = 50;

/// The API's limit on keyterms per request.
fn max_terms(model: &str) -> usize {
    if model.starts_with("scribe_v3") { 1000 } else { 100 }
}

pub struct Scribe {
    key: String,
    model: String,
    lang: String,
    terms: Vec<String>,
    timeout: Duration,
    pub meter: Option<crate::usage::Meter>,
}

impl Scribe {
    /// `terms` is the comma-separated glossary; `screen` adds names from the
    /// focused pane after it, so the glossary wins when the limit is reached.
    pub fn from_config(cfg: &Config, terms: &str, screen: &[String]) -> Result<Self> {
        let key = crate::correct::key("ELEVENLABS_API_KEY")?;
        let lang = cfg.get_or("DICTATE_LANG", "en");
        let model = cfg.get_or("DICTATE_ELEVENLABS_MODEL", DEFAULT_MODEL);
        Ok(Self {
            key,
            lang: if lang == "auto" { String::new() } else { lang },
            terms: keyterms(terms, screen, max_terms(&model)),
            model,
            timeout: Duration::from_secs_f64(cfg.get_or("DICTATE_ELEVENLABS_TIMEOUT", "10").parse().unwrap_or(10.0)),
            meter: None,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Text for 16 kHz mono samples, sent whole (no 30 s window to respect).
    pub fn transcribe(&self, samples: &[i16]) -> Result<String> {
        let mut wav = Vec::new();
        crate::wav::encode_mono16(&mut wav, samples);
        let boundary = format!("dictate{:x}", std::process::id() as u64 ^ crate::pipeline::now_unix().to_bits());
        let mut body = Vec::new();
        let mut field = |name: &str, value: &str| {
            body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
        };
        field("model_id", &self.model);
        field("tag_audio_events", "false");
        if !self.lang.is_empty() {
            field("language_code", &self.lang);
        }
        for t in &self.terms {
            field("keyterms", t);
        }
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes());
        body.extend_from_slice(&wav);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let t = std::time::Instant::now();
        let resp = self.request(&boundary, &body);
        if let Some(m) = &self.meter {
            let secs = samples.len() as f64 / crate::wav::RATE as f64;
            // Billed per second of audio sent, failed requests included.
            m.record(crate::usage::ApiCall { api: "elevenlabs".into(), model: self.model.clone(), audio_secs: secs,
                ms: t.elapsed().as_secs_f64() * 1000.0, ok: resp.is_ok(), usd: secs / 3600.0 * m.elevenlabs_hour,
                ..Default::default() });
        }
        Ok(resp?.get("text").and_then(|t| t.as_str()).context("no text in response")?.trim().to_string())
    }

    fn request(&self, boundary: &str, body: &[u8]) -> Result<serde_json::Value> {
        let content_type = format!("multipart/form-data; boundary={boundary}");
        for attempt in 0..2 {
            let res = shared_agent()
                .post(URL)
                .timeout(self.timeout)
                .set("xi-api-key", &self.key)
                .set("Content-Type", &content_type)
                .send_bytes(body);
            match res {
                Ok(r) => return Ok(r.into_json()?),
                // A pooled keep-alive socket closed by the peer while idle fails
                // immediately with Io on POST; ureq drops it from the pool, so one
                // retry opens a fresh connection cleanly.
                Err(ureq::Error::Transport(ref t))
                    if attempt == 0 && t.kind() == ureq::ErrorKind::Io =>
                {
                    continue;
                }
                Err(e) => {
                    return Err(match e {
                        ureq::Error::Status(code, r) => anyhow::anyhow!(
                            "HTTP {code}: {}",
                            r.into_string().unwrap_or_default().chars().take(200).collect::<String>()
                        ),
                        ureq::Error::Transport(t) => anyhow::anyhow!("{}", t.kind()),
                    });
                }
            }
        }
        unreachable!()
    }
}

fn shared_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .max_idle_connections(4)
            .max_idle_connections_per_host(2)
            .build()
    })
}

fn keyterms(terms: &str, screen: &[String], max: usize) -> Vec<String> {
    crate::target::merge_terms(terms, screen)
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.chars().count() <= MAX_TERM_CHARS)
        .take(max)
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyterms_put_the_glossary_first_and_respect_the_limits() {
        let screen = vec!["wgpu".to_string(), "luna".into(), "x".repeat(51), "gi_probe".into()];
        assert_eq!(keyterms("Luna, Locika,", &screen, 100), ["Luna", "Locika", "wgpu", "gi_probe"]);
        assert_eq!(keyterms("Luna, Locika", &screen, 3), ["Luna", "Locika", "wgpu"]);
        assert_eq!((max_terms("scribe_v3"), max_terms("scribe_v2")), (1000, 100));
    }
}
