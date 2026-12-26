use super::migration_backend::{Call, Recorder};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use vibelang_core::reload::ScriptState;
use vibelang_core::{
    Beat, GroupId, ReloadMessage, Runtime, SyncMessage, SynthDefMessage, TransportMessage, VoiceId,
};
use vibelang_rhai::ScriptEngine;

pub static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static NEXT: AtomicU64 = AtomicU64::new(0);

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}
pub fn source(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap()
}

// Select one active fence under an exact documented section; never execute all
// fences or the extension/network tutorials by discovery.
pub fn fence(path: &str, section: &str, ordinal: usize) -> String {
    let text = source(path);
    let start = text
        .find(section)
        .unwrap_or_else(|| panic!("missing section {path}: {section}"));
    let selected = &text[start..];
    let fences: Vec<_> = selected.split("```").skip(1).step_by(2).collect();
    let (language, body) = fences[ordinal].split_once('\n').unwrap();
    assert!(matches!(language.trim(), "rhai" | "ts"));
    body.to_string()
}

pub fn extracted(mode: &str) -> Vec<(String, String)> {
    let output = std::process::Command::new("node")
        .arg(root().join("crates/vibelang-rhai/tests/support/migration_sources.cjs"))
        .arg(mode)
        .arg(root())
        .output()
        .expect("precondition: `node` on PATH (the extractor also needs landing-page/node_modules from `npm ci`)");
    assert!(
        output.status.success(),
        "source extractor {mode}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.ends_with('\0'));
    let fields: Vec<_> = text.trim_end_matches('\0').split('\0').collect();
    assert_eq!(fields.len() % 2, 0);
    fields
        .chunks_exact(2)
        .map(|pair| (pair[0].into(), pair[1].into()))
        .collect()
}

pub struct Assets(pub PathBuf);
impl Assets {
    pub fn new() -> Self {
        let parent = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("migration-fixtures");
        std::fs::create_dir_all(&parent).unwrap();
        let path = parent.join(format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).expect("checked absent, unique fixture directory");
        let result = Self(path);
        for file in [
            "assets/pluck_a3.wav",
            "assets/pluck_a4.wav",
            "path/to/pluck_a3.wav",
            "path/to/pluck_a4.wav",
        ] {
            result.wav(file, 10);
        }
        let regions = "<group> ampeg_attack=0.001 ampeg_release=0.15\n<region> sample=pluck_a3.wav pitch_keycenter=57 lokey=0 hikey=59\n<region> sample=pluck_a4.wav pitch_keycenter=69 lokey=60 hikey=127\n";
        result.write("assets/regions.sfz", regions);
        result.write("assets/tutorial_pluck.sfz", "#include \"regions.sfz\"\n");
        result.write("path/to/regions.sfz", regions);
        result.write("path/to/piano.sfz", "#include \"regions.sfz\"\n");
        result
    }
    pub fn write(&self, path: &str, text: &str) -> PathBuf {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }
    pub fn wav(&self, path: &str, value: i16) {
        let mut bytes = Vec::new();
        bytes.extend(b"RIFF");
        bytes.extend(292u32.to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(48000u32.to_le_bytes());
        bytes.extend(96000u32.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(256u32.to_le_bytes());
        for _ in 0..128 {
            bytes.extend(value.to_le_bytes());
        }
        assert_eq!(bytes.len(), 300);
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
}
impl Drop for Assets {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

pub struct Fixture {
    pub runtime: Runtime<Recorder>,
    pub backend: Recorder,
    pub engine: ScriptEngine,
    pub assets: Assets,
}
impl Fixture {
    pub async fn new() -> Self {
        #[cfg(all(feature = "native", feature = "midi"))]
        super::runtime_ownership_integration::install_deploy_recorder();
        #[cfg(not(all(feature = "native", feature = "midi")))]
        vibelang_dsp::set_deploy_callback(|_| Ok(()));
        let backend = Recorder::default();
        let runtime = Runtime::new(backend.clone());
        runtime
            .load_builtins()
            .await
            .expect("real built-in sample/SFZ/routing definitions");
        backend.clear();
        let mut engine = ScriptEngine::new();
        engine.add_import_path(root().join("crates/vibelang-std"));
        engine.add_import_path(root());
        engine.set_buffer_allocator(runtime.state().read().await.buffer_ids.clone());
        #[cfg(feature = "midi")]
        super::migration_backend::midi::inject(&mut engine);
        Self {
            runtime,
            backend,
            engine,
            assets: Assets::new(),
        }
    }
    pub fn evaluate(&mut self, text: &str) -> ScriptState {
        let path = self.assets.write("caller.vibe", text);
        self.engine
            .compile(text)
            .expect("actual engine compilation");
        self.engine
            .execute_file(path)
            .unwrap_or_else(|e| panic!("actual script evaluation: {e}"))
    }
    pub async fn apply(&mut self, authored: ScriptState) {
        let mut definitions = vibelang_dsp::get_all_synthdefs_encoded();
        definitions.extend(vibelang_dsp::get_all_effects_encoded());
        for (name, data) in definitions {
            self.runtime
                .send(SynthDefMessage::Load { name, data }.into())
                .await
                .unwrap();
        }
        self.receipt().await;
        self.runtime
            .send(ReloadMessage::Apply { state: authored }.into())
            .await
            .unwrap();
        self.receipt().await;
    }
    pub async fn receipt(&mut self) {
        let (notify, mut result) = tokio::sync::oneshot::channel();
        self.runtime
            .send(SyncMessage::SyncAndNotify { notify }.into())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                self.runtime.tick().await;
                match result.try_recv() {
                    Ok(result) => {
                        result.expect("real application/barrier receipt");
                        break;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                        tokio::task::yield_now().await
                    }
                    Err(e) => panic!("receipt dropped: {e}"),
                }
            }
        })
        .await
        .expect("bounded caller receipt");
    }
    pub async fn play(&mut self, beat: f64) {
        self.runtime
            .send(TransportMessage::Stop.into())
            .await
            .unwrap();
        self.runtime
            .send(
                TransportMessage::Seek {
                    beat: Beat::from_f64(beat),
                }
                .into(),
            )
            .await
            .unwrap();
        self.runtime
            .send(TransportMessage::Start.into())
            .await
            .unwrap();
        self.runtime.tick().await;
    }
    pub fn synths(
        &self,
        name: &str,
    ) -> Vec<(
        vibelang_core::NodeId,
        vibelang_core::ParamMap,
        Option<vibelang_core::compat::Instant>,
    )> {
        self.backend
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::Synth(def, node, _, params, at) if def == name => Some((node, params, at)),
                _ => None,
            })
            .collect()
    }
}

pub fn voice(authored: &ScriptState, name: &str) -> VoiceId {
    *authored
        .voices
        .iter()
        .find(|(_, c)| c.name == name)
        .unwrap_or_else(|| panic!("voice {name}"))
        .0
}
pub fn group(authored: &ScriptState, name: &str) -> GroupId {
    *authored
        .groups
        .iter()
        .find(|(_, c)| c.name == name)
        .unwrap_or_else(|| panic!("group {name}"))
        .0
}
