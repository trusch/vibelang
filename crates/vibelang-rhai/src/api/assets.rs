//! Samples from URLs.
//!
//! `sample("kick", "https://example.org/kick.wav")` downloads the file once
//! into `.vibe-assets/` next to the root script and then behaves like a local
//! sample. A project made of several `.vibe` files shares that one directory.
//!
//! - The asset directory is checked first; a resolved URL never touches the
//!   network again.
//! - A `.zip` is unpacked. `url#path/in/archive.wav` picks a file; without a
//!   fragment the archive must contain exactly one audio file.
//! - Formats the audio server cannot read directly are converted to WAV.
//!
//! Downloading, unpacking and converting use `curl`, `unzip` and `ffmpeg`.

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// Directory created next to the root script.
pub const ASSET_DIR: &str = ".vibe-assets";

/// Formats scsynth loads without conversion.
const DIRECT: &[&str] = &["wav", "aif", "aiff", "flac", "ogg"];
/// Everything we are willing to treat as a sample inside an archive.
const AUDIO: &[&str] = &[
    "wav", "aif", "aiff", "flac", "ogg", "mp3", "m4a", "aac", "opus", "wma",
];

/// True for paths that `sample()` should fetch instead of open.
pub fn is_url(path: &str) -> bool {
    path.starts_with("http://") || path.starts_with("https://")
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// FNV-1a: a stable, dependency-free key for a URL.
fn url_key(url: &str) -> String {
    let hash = url.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

/// A readable, filesystem-safe name taken from the last URL path segment.
fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit('/').next().unwrap_or("");
    let safe: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim_matches('.').to_string();
    if safe.is_empty() {
        "sample".to_string()
    } else {
        safe
    }
}

/// A relative path with no `..`, root or prefix parts.
fn safe_relative(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    let ok = path
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    (ok && path
        .components()
        .any(|part| matches!(part, Component::Normal(_))))
    .then(|| path.to_path_buf())
}

fn run(tool: &str, command: &mut Command, what: &str) -> Result<(), String> {
    let status = command.status().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("`{tool}` is not installed; it is needed to {what}")
        } else {
            format!("could not run `{tool}` to {what}: {error}")
        }
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{tool}` failed to {what} ({status})"))
    }
}

fn audio_files(dir: &Path, base: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            audio_files(&path, base, found);
        } else if AUDIO.contains(&extension(&path).as_str()) {
            if let Ok(relative) = path.strip_prefix(base) {
                found.push(relative.to_path_buf());
            }
        }
    }
}

/// Resolve `url` to a local sample file below `<root script dir>/.vibe-assets`.
///
/// `root_file` is the script passed to `vibe run`, so every file of a project
/// shares one asset directory.
pub fn resolve_sample_url(url: &str, root_file: &Path) -> Result<PathBuf, String> {
    let project = root_file.parent().unwrap_or_else(|| Path::new("."));
    let project = if project.as_os_str().is_empty() {
        Path::new(".")
    } else {
        project
    };
    let assets = project.join(ASSET_DIR);

    let (location, member) = match url.split_once('#') {
        Some((location, member)) if !member.is_empty() => (location, Some(member)),
        Some((location, _)) => (location, None),
        None => (url, None),
    };
    // The fragment is part of the key: two files of one archive are two assets.
    let key = url_key(url);
    let marker = assets.join(format!("{key}.path"));

    // Asset directory first: a resolved URL is a local file from here on.
    if let Ok(recorded) = std::fs::read_to_string(&marker) {
        if let Some(relative) = safe_relative(recorded.trim()) {
            let local = assets.join(relative);
            if local.is_file() {
                return Ok(local);
            }
        }
    }

    std::fs::create_dir_all(&assets)
        .map_err(|error| format!("could not create {}: {error}", assets.display()))?;

    // The download is keyed by the location alone, so the files of one
    // archive share a single download.
    let name = file_name(location);
    let download_name = format!("{}-{name}", url_key(location));
    let download = assets.join(&download_name);
    if !download.is_file() {
        let partial = assets.join(format!("{download_name}.part"));
        eprintln!("Downloading sample {location}");
        let fetched = run(
            "curl",
            Command::new("curl")
                .args(["--fail", "--location", "--proto", "=http,https"])
                .args(["--connect-timeout", "20", "--progress-bar", "--output"])
                .arg(&partial)
                .arg(location)
                .stdin(Stdio::null())
                .stdout(Stdio::null()),
            &format!("download {location}"),
        );
        if let Err(error) = fetched {
            let _ = std::fs::remove_file(&partial);
            return Err(error);
        }
        std::fs::rename(&partial, &download)
            .map_err(|error| format!("could not store {}: {error}", download.display()))?;
    }

    let mut relative = PathBuf::from(&download_name);
    if extension(&download) == "zip" {
        let unpacked_name = format!("{download_name}.d");
        let unpacked = assets.join(&unpacked_name);
        if !unpacked.is_dir() {
            let partial = assets.join(format!("{unpacked_name}.part"));
            let _ = std::fs::remove_dir_all(&partial);
            let extracted = run(
                "unzip",
                Command::new("unzip")
                    .args(["-q", "-o"])
                    .arg(&download)
                    .arg("-d")
                    .arg(&partial)
                    .stdin(Stdio::null()),
                &format!("unpack {name}"),
            );
            if let Err(error) = extracted {
                let _ = std::fs::remove_dir_all(&partial);
                return Err(error);
            }
            std::fs::rename(&partial, &unpacked)
                .map_err(|error| format!("could not store {}: {error}", unpacked.display()))?;
        }
        let chosen = match member {
            Some(member) => {
                let member = safe_relative(member)
                    .ok_or_else(|| format!("`#{member}` is not a path inside the archive"))?;
                if !unpacked.join(&member).is_file() {
                    return Err(format!(
                        "{name} has no file `{}`; pick one with url#path/in/archive.wav",
                        member.display()
                    ));
                }
                member
            }
            None => {
                let mut found = Vec::new();
                audio_files(&unpacked, &unpacked, &mut found);
                match found.len() {
                    1 => found.remove(0),
                    0 => return Err(format!("{name} contains no audio file")),
                    count => {
                        let listed: Vec<_> = found
                            .iter()
                            .take(8)
                            .map(|path| path.display().to_string())
                            .collect();
                        return Err(format!(
                            "{name} contains {count} audio files; pick one with \
                             url#path/in/archive.wav. Found: {}{}",
                            listed.join(", "),
                            if count > listed.len() { ", ..." } else { "" }
                        ));
                    }
                }
            }
        };
        relative = Path::new(&unpacked_name).join(chosen);
    } else if member.is_some() {
        return Err(format!(
            "`#...` selects a file inside a .zip archive, but {name} is not one"
        ));
    }

    if !DIRECT.contains(&extension(&relative).as_str()) {
        let source = assets.join(&relative);
        let mut converted = relative.clone().into_os_string();
        converted.push(".wav");
        let converted = PathBuf::from(converted);
        let target = assets.join(&converted);
        if !target.is_file() {
            let mut partial = target.clone().into_os_string();
            partial.push(".part.wav");
            let partial = PathBuf::from(partial);
            let done = run(
                "ffmpeg",
                Command::new("ffmpeg")
                    .args(["-nostdin", "-v", "error", "-y", "-i"])
                    .arg(&source)
                    .arg(&partial),
                &format!("convert {name} to WAV"),
            );
            if let Err(error) = done {
                let _ = std::fs::remove_file(&partial);
                return Err(error);
            }
            std::fs::rename(&partial, &target)
                .map_err(|error| format!("could not store {}: {error}", target.display()))?;
        }
        relative = converted;
    }

    std::fs::write(&marker, relative.to_string_lossy().as_bytes())
        .map_err(|error| format!("could not write {}: {error}", marker.display()))?;
    Ok(assets.join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn have(tool: &str) -> bool {
        Command::new(tool)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
            || Command::new(tool)
                .arg("-v")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok()
    }

    /// A 100-frame mono 16-bit WAV.
    fn wav() -> Vec<u8> {
        let data = vec![0u8; 200];
        let mut out = Vec::new();
        out.extend(b"RIFF");
        out.extend(&(36 + data.len() as u32).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(&16u32.to_le_bytes());
        out.extend(&1u16.to_le_bytes());
        out.extend(&1u16.to_le_bytes());
        out.extend(&48_000u32.to_le_bytes());
        out.extend(&96_000u32.to_le_bytes());
        out.extend(&2u16.to_le_bytes());
        out.extend(&16u16.to_le_bytes());
        out.extend(b"data");
        out.extend(&(data.len() as u32).to_le_bytes());
        out.extend(data);
        out
    }

    /// A stored (uncompressed) zip of the given files.
    fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for &byte in bytes {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xedb8_8320 & (!(crc & 1)).wrapping_add(1));
                }
            }
            !crc
        }
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, body) in files {
            let offset = out.len() as u32;
            let crc = crc32(body);
            let header = |out: &mut Vec<u8>| {
                out.extend(&20u16.to_le_bytes()); // version needed
                out.extend(&0u16.to_le_bytes()); // flags
                out.extend(&0u16.to_le_bytes()); // stored
                out.extend(&0u32.to_le_bytes()); // time, date
                out.extend(&crc.to_le_bytes());
                out.extend(&(body.len() as u32).to_le_bytes());
                out.extend(&(body.len() as u32).to_le_bytes());
                out.extend(&(name.len() as u16).to_le_bytes());
                out.extend(&0u16.to_le_bytes()); // extra
            };
            out.extend(&0x0403_4b50u32.to_le_bytes());
            header(&mut out);
            out.extend(name.as_bytes());
            out.extend(*body);
            central.extend(&0x0201_4b50u32.to_le_bytes());
            central.extend(&20u16.to_le_bytes()); // version made by
            header(&mut central);
            central.extend(&0u16.to_le_bytes()); // comment
            central.extend(&0u16.to_le_bytes()); // disk
            central.extend(&0u16.to_le_bytes()); // internal attributes
            central.extend(&0u32.to_le_bytes()); // external attributes
            central.extend(&offset.to_le_bytes());
            central.extend(name.as_bytes());
        }
        let start = out.len() as u32;
        out.extend(&central);
        out.extend(&0x0605_4b50u32.to_le_bytes());
        out.extend(&0u32.to_le_bytes()); // disk numbers
        out.extend(&(files.len() as u16).to_le_bytes());
        out.extend(&(files.len() as u16).to_le_bytes());
        out.extend(&(central.len() as u32).to_le_bytes());
        out.extend(&start.to_le_bytes());
        out.extend(&0u16.to_le_bytes());
        out
    }

    /// Serves `body` for every request and counts the requests.
    fn serve(body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counter.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (format!("http://{address}"), hits)
    }

    /// A scratch project directory, removed when dropped.
    struct Project(PathBuf);

    impl Project {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn project() -> (Project, PathBuf) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "vibelang-assets-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("main.vibe");
        std::fs::write(&root, "").unwrap();
        (Project(dir), root)
    }

    #[test]
    fn names_and_keys_are_stable_and_safe() {
        assert!(is_url("https://example.org/a.wav") && is_url("http://x/y"));
        assert!(!is_url("samples/a.wav") && !is_url("ftp://x/a.wav"));
        assert_eq!(
            file_name("https://example.org/drums/Kick%2001.wav?dl=1"),
            "Kick_2001.wav"
        );
        assert_eq!(file_name("https://example.org/"), "sample");
        assert_eq!(url_key("a"), url_key("a"));
        assert_ne!(url_key("a"), url_key("b"));
        assert!(safe_relative("kit/kick.wav").is_some());
        assert!(safe_relative("../kick.wav").is_none());
        assert!(safe_relative("/etc/passwd").is_none());
        assert!(safe_relative("").is_none());
    }

    #[test]
    fn a_wav_is_downloaded_once_and_then_served_from_the_asset_directory() {
        if !have("curl") {
            return;
        }
        let (base, hits) = serve(wav());
        let (dir, root) = project();
        let url = format!("{base}/kick.wav");

        let first = resolve_sample_url(&url, &root).unwrap();
        assert!(first.starts_with(dir.path().join(ASSET_DIR)));
        assert_eq!(std::fs::read(&first).unwrap(), wav());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let second = resolve_sample_url(&url, &root).unwrap();
        assert_eq!(second, first);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "the asset directory is checked first"
        );
    }

    #[test]
    fn a_failed_download_leaves_no_asset_behind() {
        if !have("curl") {
            return;
        }
        let (dir, root) = project();
        // Port 9 (discard) refuses connections on a normal host.
        let error = resolve_sample_url("http://127.0.0.1:9/kick.wav", &root).unwrap_err();
        assert!(error.contains("download"), "{error}");
        let left: Vec<_> = std::fs::read_dir(dir.path().join(ASSET_DIR))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_zip_is_unpacked_and_a_fragment_picks_the_file() {
        if !have("curl") || !have("unzip") {
            return;
        }
        let sample = wav();
        let (base, hits) = serve(zip(&[
            ("kit/kick.wav", &sample),
            ("kit/snare.wav", &sample),
        ]));
        let (_dir, root) = project();

        let kick = resolve_sample_url(&format!("{base}/kit.zip#kit/kick.wav"), &root).unwrap();
        assert!(kick.ends_with("kit/kick.wav"));
        assert_eq!(std::fs::read(&kick).unwrap(), sample);

        let snare = resolve_sample_url(&format!("{base}/kit.zip#kit/snare.wav"), &root).unwrap();
        assert!(snare.ends_with("kit/snare.wav"));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one archive, one download");

        let ambiguous = resolve_sample_url(&format!("{base}/kit.zip"), &root).unwrap_err();
        assert!(ambiguous.contains("2 audio files"), "{ambiguous}");
        let missing = resolve_sample_url(&format!("{base}/kit.zip#kit/hat.wav"), &root);
        assert!(missing.unwrap_err().contains("no file"));
        let escape = resolve_sample_url(&format!("{base}/kit.zip#../main.vibe"), &root);
        assert!(escape.unwrap_err().contains("not a path inside"));
    }

    #[test]
    fn a_zip_with_one_audio_file_needs_no_fragment() {
        if !have("curl") || !have("unzip") {
            return;
        }
        let sample = wav();
        let (base, _) = serve(zip(&[("readme.txt", b"hi"), ("loop.wav", &sample)]));
        let (_dir, root) = project();
        let found = resolve_sample_url(&format!("{base}/loop.zip"), &root).unwrap();
        assert!(found.ends_with("loop.wav"));
    }

    #[test]
    fn other_formats_are_converted_to_wav() {
        if !have("curl") || !have("ffmpeg") {
            return;
        }
        // The bytes are a WAV; the `.mp3` name is what triggers conversion,
        // and ffmpeg detects the real container.
        let (base, _) = serve(wav());
        let (_dir, root) = project();
        let converted = resolve_sample_url(&format!("{base}/take.mp3"), &root).unwrap();
        assert_eq!(extension(&converted), "wav");
        assert_eq!(&std::fs::read(&converted).unwrap()[..4], b"RIFF");
    }

    #[test]
    fn a_url_sample_is_a_script_error_without_network_access() {
        // No extension config: this is what HTTP /eval and --no-net give.
        let mut engine = crate::ScriptEngine::new();
        let error = engine
            .execute(r#"sample("kick", "https://example.org/kick.wav");"#)
            .unwrap_err()
            .to_string();
        assert!(error.contains("network access is off"), "{error}");
    }

    #[cfg(feature = "ext-net")]
    #[test]
    fn a_url_sample_resolves_through_the_script_api_and_registers_a_local_path() {
        if !have("curl") {
            return;
        }
        let (base, hits) = serve(wav());
        let (dir, root) = project();
        std::fs::write(
            &root,
            format!(r#"let kick = sample("kick", "{base}/kick.wav");"#),
        )
        .unwrap();
        let mut engine = crate::ScriptEngine::new();
        engine.register_all_extensions();
        let state = engine.execute_file(&root).unwrap();
        let sample = state.samples.values().next().unwrap();
        assert!(sample.path.starts_with(dir.path().join(ASSET_DIR)));
        assert!(sample.path.is_file());
        assert!(sample.mtime.is_some(), "treated like any local sample");

        // A second evaluation is a pure asset-directory lookup.
        engine.execute_file(&root).unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
