//! Transcription backends.
//!
//! Ports `transcribe_whisper` (resident server preferred, `whisper-cli`
//! fallback — server is an optimization, never a dependency) and
//! `transcribe_parakeet` (one-shot only, always pays model load).
//!
//! Phase 1 shells out to `curl` + `whisper-cli` / `parakeet-cli` exactly
//! like bash. `--form-string` semantics preserved: prompt/language sent
//! literally, `@`-leading values must not become file references.
//! Binary paths are struct fields (defaulting to `curl`/`whisper-cli`)
//! so tests inject fakes without touching `PATH`.

use anyhow::{Context, Result};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Whisper,
    Parakeet,
}

impl Engine {
    pub fn parse(s: &str) -> Self {
        match s {
            "parakeet" => Self::Parakeet,
            _ => Self::Whisper,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WhisperConfig {
    /// Empty string forces CLI (mirrors `${SERVER-...}` + `-n` checks).
    pub server: String,
    pub model: String,
    pub language: String,
    pub prompt: String,
    pub threads: u32,
    pub vad_model: Option<String>,
    pub vad_threshold: String,
    pub curl_bin: String,
    pub whisper_bin: String,
}

impl WhisperConfig {
    pub fn new(server: &str, model: &str, language: &str, prompt: &str, threads: u32) -> Self {
        Self {
            server: server.to_string(),
            model: model.to_string(),
            language: language.to_string(),
            prompt: prompt.to_string(),
            threads,
            vad_model: None,
            vad_threshold: "0.5".into(),
            curl_bin: "curl".into(),
            whisper_bin: "whisper-cli".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ParakeetConfig {
    pub model: String,
    pub threads: u32,
    pub bin: String,
}

pub trait Transcriber {
    fn transcribe(&self, wav: &Path) -> Result<String>;
}

/// `jq -er '.text'` semantics: response must contain a string `.text`;
/// missing/null/non-string is an error (falls through to CLI fallback),
/// never silent empty success.
pub fn parse_inference_text(json: &str) -> Result<String> {
    let v: serde_json::Value =
        serde_json::from_str(json).context("dictate: bad transcription response")?;
    match v.get("text") {
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        _ => anyhow::bail!("dictate: transcription response has no .text"),
    }
}

/// Exact curl argv (after binary). `--form-string` keeps `@...` literal.
pub fn curl_inference_args(server: &str, wav: &Path, language: &str, prompt: &str) -> Vec<String> {
    vec![
        "-sf".into(),
        "--connect-timeout".into(),
        "2".into(),
        "--max-time".into(),
        "120".into(),
        format!("{}/inference", server.trim_end_matches('/')),
        "-F".into(),
        format!("file=@{}", wav.display()),
        "-F".into(),
        "response_format=json".into(),
        "--form-string".into(),
        format!("language={language}"),
        "--form-string".into(),
        format!("prompt={prompt}"),
        "-F".into(),
        "temperature=0.0".into(),
    ]
}

pub fn whisper_cli_args(cfg: &WhisperConfig, wav: &Path) -> Vec<String> {
    let mut a = vec![
        "-m".into(),
        cfg.model.clone(),
        "-f".into(),
        wav.display().to_string(),
        "-l".into(),
        cfg.language.clone(),
        "-nt".into(),
        "-np".into(),
        "-sns".into(),
    ];
    if let Some(vm) = &cfg.vad_model {
        a.extend(["--vad".into(), "-vm".into(), vm.clone(), "-vt".into(), cfg.vad_threshold.clone()]);
    }
    a.extend(["-t".into(), cfg.threads.to_string(), "--prompt".into(), cfg.prompt.clone()]);
    a
}

/// Sends `wav` directly to `whisper-server`'s `/inference` endpoint as
/// RFC 7578 `multipart/form-data` (avoiding a `curl` subprocess) and parses
/// the `.text` field from the JSON response.
///
/// `language` and `prompt` are written verbatim into multipart form fields, so
/// `@`-leading values are always transmitted literally.
pub fn post_whisper_inference(
    server: &str,
    wav: &Path,
    language: &str,
    prompt: &str,
) -> Result<String> {
    let wav_bytes =
        std::fs::read(wav).with_context(|| format!("dictate: cannot read {}", wav.display()))?;
    let filename = wav
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("audio.wav")
        .replace(['"', '\r', '\n'], "_");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let boundary = format!("----dictate-{}-{nanos:x}", std::process::id());

    let mut body = Vec::with_capacity(wav_bytes.len() + 512 + language.len() + prompt.len());
    body.extend_from_slice(
        format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&wav_bytes);
    body.extend_from_slice(b"\r\n");

    let mut add_field = |name: &str, value: &str| {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"{name}\"\r\n\r\n\
                 {value}\r\n"
            )
            .as_bytes(),
        );
    };
    add_field("response_format", "json");
    add_field("language", language);
    add_field("prompt", prompt);
    add_field("temperature", "0.0");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let url = format!("{}/inference", server.trim_end_matches('/'));
    let content_type = format!("multipart/form-data; boundary={boundary}");
    for attempt in 0..2 {
        match whisper_http_agent()
            .post(&url)
            .set("Content-Type", &content_type)
            .send_bytes(&body)
        {
            Ok(resp) => {
                let resp_text = resp
                    .into_string()
                    .context("dictate: bad whisper-server response")?;
                return parse_inference_text(&resp_text);
            }
            Err(ureq::Error::Transport(ref t))
                if attempt == 0 && t.kind() == ureq::ErrorKind::Io =>
            {
                continue;
            }
            Err(e) => return Err(e).context("dictate: whisper-server request failed"),
        }
    }
    unreachable!()
}

fn whisper_http_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_secs(2))
            .timeout(std::time::Duration::from_secs(120))
            .max_idle_connections(4)
            .max_idle_connections_per_host(4)
            .build()
    })
}

/// Full whisper path: server first, CLI fallback on any failure.
/// `log: &Path` receives the same `note: ...` lines bash appends to `$LOG`,
/// plus backend stderr (bash `2>>"$LOG"` on every backend call, so a
/// "transcription failed" always has its backend message in the log).
pub fn transcribe_whisper(wav: &Path, cfg: &WhisperConfig, log: &Path) -> Result<String> {
    if !cfg.server.is_empty() {
        if cfg.curl_bin == "curl" {
            match post_whisper_inference(&cfg.server, wav, &cfg.language, &cfg.prompt) {
                Ok(text) => return Ok(text),
                Err(e) => append_line(log, &format!("whisper-server: {e:#}")),
            }
        } else {
            let args = curl_inference_args(&cfg.server, wav, &cfg.language, &cfg.prompt);
            if let Ok(out) = std::process::Command::new(&cfg.curl_bin).args(&args).output() {
                append_bytes(log, &out.stderr);
                if out.status.success() {
                    let body = String::from_utf8_lossy(&out.stdout);
                    if let Ok(text) = parse_inference_text(&body) {
                        return Ok(text);
                    }
                }
            }
        }
        append_line(log, "note: server unreachable or bad response, using whisper-cli");
    }
    let args = whisper_cli_args(cfg, wav);
    let out = std::process::Command::new(&cfg.whisper_bin)
        .args(&args)
        .output()
        .with_context(|| format!("dictate: cannot run {}", cfg.whisper_bin))?;
    append_bytes(log, &out.stderr);
    if !out.status.success() {
        anyhow::bail!("dictate: transcription failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn transcribe_parakeet(wav: &Path, cfg: &ParakeetConfig, log: &Path) -> Result<String> {
    let out = std::process::Command::new(&cfg.bin)
        .args([
            "-m", &cfg.model,
            "-f", &wav.to_string_lossy(),
            "-np", "-t", &cfg.threads.to_string(),
        ])
        .output()
        .with_context(|| format!("dictate: cannot run {}", cfg.bin))?;
    append_bytes(log, &out.stderr);
    if !out.status.success() {
        anyhow::bail!("dictate: transcription failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn append_bytes(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    if bytes.is_empty() {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(bytes);
        if !bytes.ends_with(b"\n") {
            let _ = writeln!(f);
        }
    }
}

fn append_line(path: &Path, line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn inference_text_requires_string_field() {
        assert_eq!(parse_inference_text(r#"{"text":"hello"}"#).unwrap(), "hello");
        assert!(parse_inference_text(r#"{"nope":1}"#).is_err());
        assert!(parse_inference_text(r#"{"text":null}"#).is_err());
        assert!(parse_inference_text(r#"{"text":42}"#).is_err());
        assert!(parse_inference_text("not json").is_err());
    }

    #[test]
    fn curl_uses_form_string_for_literal_values() {
        // Port of check_transcription.py: language/prompt forwarded literally.
        for (lang, prompt) in [
            ("auto", "example-project, sub-agent"),
            ("en", ""),
            ("", "@not-a-file;type=text/plain, $(literal) café"),
        ] {
            let args = curl_inference_args("http://127.0.0.1:8127", Path::new("f.wav"), lang, prompt);
            let forms: Vec<&str> = args
                .windows(2)
                .filter(|w| w[0] == "--form-string")
                .map(|w| w[1].as_str())
                .collect();
            assert!(forms.contains(&format!("prompt={prompt}").as_str()), "{forms:?}");
            assert!(forms.contains(&format!("language={lang}").as_str()), "{forms:?}");
            // No `-F prompt=...` (would interpret `@` as file).
            assert!(!args.windows(2).any(|w| w[0] == "-F" && w[1].starts_with("prompt=")));
        }
    }

    fn fake_bin(dir: &Path, name: &str, script: &str) -> String {
        let p = dir.join(name);
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn server_success_used_and_cli_skipped() {
        let _exec_guard = crate::FAKE_EXEC_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let curl = fake_bin(tmp.path(), "curl", "#!/bin/sh\necho '{\"text\":\"recognized text\"}'\n");
        let cli = fake_bin(tmp.path(), "whisper-cli", "#!/bin/sh\necho CLI-SHOULD-NOT-RUN; exit 3\n");
        let mut cfg = WhisperConfig::new("http://127.0.0.1:8127", "m.bin", "auto", "p", 8);
        cfg.curl_bin = curl;
        cfg.whisper_bin = cli;
        let log = tmp.path().join("log");
        let text = transcribe_whisper(Path::new("f.wav"), &cfg, &log).unwrap();
        assert_eq!(text, "recognized text");
    }

    #[test]
    fn bad_server_response_falls_back_to_cli() {
        let _exec_guard = crate::FAKE_EXEC_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let curl = fake_bin(tmp.path(), "curl", "#!/bin/sh\necho '{\"error\":1}'\n");
        let cli = fake_bin(tmp.path(), "whisper-cli", "#!/bin/sh\necho fallback-text\n");
        let mut cfg = WhisperConfig::new("http://x", "m.bin", "auto", "p", 8);
        cfg.curl_bin = curl;
        cfg.whisper_bin = cli;
        let log = tmp.path().join("log");
        let text = transcribe_whisper(Path::new("f.wav"), &cfg, &log).unwrap();
        assert_eq!(text.trim(), "fallback-text");
        assert!(std::fs::read_to_string(&log).unwrap().contains("using whisper-cli"));
    }

    #[test]
    fn unreachable_server_falls_back_to_cli() {
        let _exec_guard = crate::FAKE_EXEC_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let curl = fake_bin(tmp.path(), "curl", "#!/bin/sh\nexit 7\n");
        let cli = fake_bin(tmp.path(), "whisper-cli", "#!/bin/sh\necho cli-text\n");
        let mut cfg = WhisperConfig::new("http://x", "m.bin", "auto", "p", 8);
        cfg.curl_bin = curl;
        cfg.whisper_bin = cli;
        let text = transcribe_whisper(Path::new("f.wav"), &cfg, &tmp.path().join("log")).unwrap();
        assert_eq!(text.trim(), "cli-text");
    }

    #[test]
    fn empty_server_forces_cli() {
        let _exec_guard = crate::FAKE_EXEC_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let curl = fake_bin(tmp.path(), "curl", "#!/bin/sh\necho SHOULD-NOT-RUN; exit 0\n");
        let cli = fake_bin(tmp.path(), "whisper-cli", "#!/bin/sh\necho direct\n");
        let mut cfg = WhisperConfig::new("", "m.bin", "auto", "p", 8);
        cfg.curl_bin = curl;
        cfg.whisper_bin = cli;
        let text = transcribe_whisper(Path::new("f.wav"), &cfg, &tmp.path().join("log")).unwrap();
        assert_eq!(text.trim(), "direct");
    }

    /// Reads a complete HTTP/1.1 request (headers + `Content-Length` body) as raw bytes.
    fn read_http_request(conn: &mut std::net::TcpStream) -> Vec<u8> {
        use std::io::Read;
        let mut data = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&data[..end]);
                let len = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                if data.len() >= end + 4 + len {
                    data.truncate(end + 4 + len);
                    return data;
                }
            }
            match conn.read(&mut buf) {
                Ok(0) | Err(_) => return data,
                Ok(n) => data.extend_from_slice(&buf[..n]),
            }
        }
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    #[test]
    fn post_whisper_inference_sends_multipart_and_parses_text() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let wav_path = tmp.path().join("clip.wav");
        let wav_bytes = b"RIFF\x00\x01\x02\xffWAVEfmt \x10\x00\x00\x00data";
        std::fs::write(&wav_path, wav_bytes).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server_url = format!("http://{}/", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let req = read_http_request(&mut conn);
            tx.send(req).unwrap();
            let resp_body = r#"{"text":"hello from whisper-server"}"#;
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{resp_body}",
                resp_body.len()
            );
        });

        let prompt = "@not-a-file;type=text/plain, $(literal) caf\u{e9}";
        let text = post_whisper_inference(&server_url, &wav_path, "en", prompt).unwrap();
        assert_eq!(text, "hello from whisper-server");

        let raw = rx.recv().unwrap();
        let header_end = find_subslice(&raw, b"\r\n\r\n").unwrap();
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body = &raw[header_end + 4..];

        assert!(headers.starts_with("POST /inference HTTP/1.1\r\n"), "{headers}");
        let boundary = headers
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.eq_ignore_ascii_case("content-type") {
                    v.split("boundary=").nth(1).map(|b| b.trim().to_string())
                } else {
                    None
                }
            })
            .expect("missing multipart boundary");

        let delim = format!("--{boundary}").into_bytes();
        let mut parts: Vec<&[u8]> = Vec::new();
        let mut rest = body;
        while let Some(pos) = find_subslice(rest, &delim) {
            let after = &rest[pos + delim.len()..];
            if after.starts_with(b"--") {
                break;
            }
            let after = after.strip_prefix(b"\r\n").unwrap_or(after);
            let Some(next_pos) = find_subslice(after, &delim) else {
                break;
            };
            let part = after[..next_pos].strip_suffix(b"\r\n").unwrap_or(&after[..next_pos]);
            parts.push(part);
            rest = &after[next_pos..];
        }

        let mut fields = std::collections::HashMap::<String, Vec<u8>>::new();
        let mut file_header = String::new();
        for part in parts {
            let sep = find_subslice(part, b"\r\n\r\n").unwrap();
            let ph = String::from_utf8_lossy(&part[..sep]).into_owned();
            let pv = &part[sep + 4..];
            let name = ph
                .split("name=\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .unwrap()
                .to_string();
            if name == "file" {
                file_header = ph;
            }
            fields.insert(name, pv.to_vec());
        }

        assert!(file_header.contains("filename=\"clip.wav\""), "{file_header}");
        assert!(file_header.contains("Content-Type: audio/wav"), "{file_header}");
        assert_eq!(fields.get("file").map(Vec::as_slice), Some(wav_bytes.as_slice()));
        assert_eq!(fields.get("response_format").map(Vec::as_slice), Some(b"json".as_slice()));
        assert_eq!(fields.get("language").map(Vec::as_slice), Some(b"en".as_slice()));
        assert_eq!(fields.get("prompt").map(Vec::as_slice), Some(prompt.as_bytes()));
        assert_eq!(fields.get("temperature").map(Vec::as_slice), Some(b"0.0".as_slice()));
    }

    #[test]
    fn in_process_http_success_and_error_fallback() {
        use std::io::Write;
        let _exec_guard = crate::FAKE_EXEC_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let wav_path = tmp.path().join("audio.wav");
        std::fs::write(&wav_path, b"RIFFfakewav").unwrap();

        // 1. Success over in-process HTTP skips whisper-cli.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            read_http_request(&mut conn);
            let body = r#"{"text":"native http ok"}"#;
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        });
        let cli_fail = fake_bin(tmp.path(), "whisper-fail", "#!/bin/sh\necho NO; exit 3\n");
        let mut cfg = WhisperConfig::new(&url, "m.bin", "auto", "p", 4);
        cfg.whisper_bin = cli_fail;
        let log = tmp.path().join("ok.log");
        assert_eq!(transcribe_whisper(&wav_path, &cfg, &log).unwrap(), "native http ok");

        // 2. Bad JSON response (missing .text) falls back to whisper-cli and logs note.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            read_http_request(&mut conn);
            let body = r#"{"error":"boom"}"#;
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        });
        let cli_ok = fake_bin(tmp.path(), "whisper-ok", "#!/bin/sh\necho fallback-cli\n");
        let mut cfg = WhisperConfig::new(&url, "m.bin", "auto", "p", 4);
        cfg.whisper_bin = cli_ok.clone();
        let log = tmp.path().join("bad.log");
        assert_eq!(transcribe_whisper(&wav_path, &cfg, &log).unwrap().trim(), "fallback-cli");
        assert!(std::fs::read_to_string(&log).unwrap().contains("using whisper-cli"));

        // 3. HTTP 500 falls back to whisper-cli.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            read_http_request(&mut conn);
            let _ = write!(conn, "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
        });
        let mut cfg = WhisperConfig::new(&url, "m.bin", "auto", "p", 4);
        cfg.whisper_bin = cli_ok.clone();
        let log = tmp.path().join("err500.log");
        assert_eq!(transcribe_whisper(&wav_path, &cfg, &log).unwrap().trim(), "fallback-cli");
        assert!(std::fs::read_to_string(&log).unwrap().contains("using whisper-cli"));

        // 4. Unreachable server falls back to whisper-cli.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let mut cfg = WhisperConfig::new(&closed_url, "m.bin", "auto", "p", 4);
        cfg.whisper_bin = cli_ok;
        let log = tmp.path().join("closed.log");
        assert_eq!(transcribe_whisper(&wav_path, &cfg, &log).unwrap().trim(), "fallback-cli");
        assert!(std::fs::read_to_string(&log).unwrap().contains("using whisper-cli"));
    }
}
