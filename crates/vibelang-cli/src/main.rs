//! VibeLang CLI - using the vibelang-core async runtime
//!
//! This is the main entry point for the vibelang command-line tool.

#[cfg(feature = "midi")]
mod midi_dispatcher;
mod render;
mod startup_profile;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use vibelang_core::mutation::{
    Atomicity, CandidateOrigin, CliMode, FailurePhase, MutationEventSink, MutationKind,
    MutationReceipt, MutationReplySink, MutationSource, ReceiptState, RequestMaterial, Submission,
    SupersessionPolicy, SupersessionReason, TerminalOutcome,
};
use vibelang_core::setup_looper_activity;
use vibelang_core::{
    setup_metering, setup_node_tracking, Message, MutationAttempt, ReloadMessage, Runtime,
    ScsynthBackend, ScsynthConfig, ScsynthProcess, TransportMessage,
};
use vibelang_rhai::{Error as RhaiError, ScriptEngine};

const RECEIPT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const SCSYNTH_STARTUP_TIMEOUT: Duration = Duration::from_secs(20);

struct TrackedMutation {
    initial_receipt: MutationReceipt,
    updates: mpsc::UnboundedReceiver<MutationReceipt>,
    runtime: Option<vibelang_core::RuntimeHandle>,
}

struct PendingCliMutation {
    versioned_source: bool,
    attempt: MutationAttempt,
    updates: mpsc::UnboundedReceiver<MutationReceipt>,
}

impl PendingCliMutation {
    fn into_tracked(
        self,
        handle: &vibelang_core::RuntimeHandle,
        initial_receipt: MutationReceipt,
    ) -> TrackedMutation {
        TrackedMutation {
            initial_receipt,
            updates: self.updates,
            runtime: Some(handle.clone()),
        }
    }
}

impl TrackedMutation {
    fn print_receipt(&self, receipt: &MutationReceipt) {
        print_receipt(receipt);
        if let Some(line) = self
            .runtime
            .as_ref()
            .and_then(|handle| source_reload_projection(handle, receipt.attempt_id))
        {
            eprintln!("{line}");
        }
    }

    async fn wait_terminal(mut self) -> Result<MutationReceipt> {
        self.print_receipt(&self.initial_receipt);
        if self.initial_receipt.state.is_terminal() {
            return Ok(self.initial_receipt);
        }
        let mut last_sequence = self.initial_receipt.event_sequence;
        loop {
            match tokio::time::timeout(RECEIPT_WAIT_TIMEOUT, self.updates.recv()).await {
                Ok(Some(receipt)) => {
                    if receipt.event_sequence <= last_sequence {
                        continue;
                    }
                    last_sequence = receipt.event_sequence;
                    self.print_receipt(&receipt);
                    if receipt.state.is_terminal() {
                        return Ok(receipt);
                    }
                }
                Ok(None) => anyhow::bail!(
                    "receipt stream closed while attempt {} remained pending after event {}",
                    self.initial_receipt.attempt_id,
                    last_sequence
                ),
                Err(_) => {
                    let observation = self
                        .runtime
                        .as_ref()
                        .and_then(|handle| {
                            source_reload_projection(handle, self.initial_receipt.attempt_id)
                        })
                        .unwrap_or_default();
                    anyhow::bail!(
                        "timed out waiting for terminal receipt: attempt {} remains pending after event {}; {}",
                        self.initial_receipt.attempt_id,
                        last_sequence,
                        observation
                    );
                }
            }
        }
    }
}

fn source_reload_projection(
    handle: &vibelang_core::RuntimeHandle,
    attempt_id: vibelang_core::mutation::AttemptId,
) -> Option<String> {
    let observation = handle.reload_observation(attempt_id).ok()?;
    let snapshot = handle.source_reload_snapshot();
    let generation = |value: Option<u64>| value.map_or_else(|| "none".into(), |n| n.to_string());
    Some(format!(
        "RELOAD generation={} state={} accepted_generation={} applied_generation={} currently_audible_generation={} fenced={} next_action={}",
        observation.generation,
        observation.state,
        generation(snapshot.accepted.as_ref().map(|c| c.generation)),
        generation(snapshot.applied.as_ref().map(|c| c.generation)),
        generation(snapshot.currently_audible_generation),
        snapshot.fenced,
        observation.next_action,
    ))
}

fn print_receipt(receipt: &MutationReceipt) {
    for line in receipt_projection(receipt) {
        match &receipt.state {
            ReceiptState::Terminal(TerminalOutcome::Rejected(_))
            | ReceiptState::Terminal(TerminalOutcome::Superseded(_))
            | ReceiptState::Terminal(TerminalOutcome::Partial(_)) => eprintln!("{line}"),
            _ => println!("{line}"),
        }
    }
}

fn receipt_projection(receipt: &MutationReceipt) -> Vec<String> {
    let revision = receipt
        .revision
        .map_or_else(|| "none".into(), |revision| revision.to_string());
    let mut lines = match &receipt.state {
        ReceiptState::Evaluating { phase } => vec![format!(
            "PENDING attempt={} revision={} stage=evaluating/{phase:?}",
            receipt.attempt_id, revision
        )],
        ReceiptState::Accepted { queue_position } => vec![format!(
            "PENDING attempt={} revision={} stage=accepted scope=queue_admitted queue_position={} (terminal truth pending)",
            receipt.attempt_id,
            revision,
            queue_position.map_or_else(|| "unknown".into(), |position| position.to_string())
        )],
        ReceiptState::Planning => vec![format!(
            "PENDING attempt={} revision={} stage=planning",
            receipt.attempt_id, revision
        )],
        ReceiptState::Staging { completed, total } => vec![format!(
            "PENDING attempt={} revision={} stage=staging readiness={completed}/{total}",
            receipt.attempt_id, revision
        )],
        ReceiptState::Committing { phase } => vec![format!(
            "PENDING attempt={} revision={} stage=committing/{phase:?}",
            receipt.attempt_id, revision
        )],
        ReceiptState::Terminal(TerminalOutcome::Applied(applied)) => vec![format!(
            "APPLIED attempt={} revision={} boundary={:?} confirmations={}",
            receipt.attempt_id,
            revision,
            applied.effective_at,
            applied.confirmations.len()
        )],
        ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) => vec![format!(
            "REJECTED attempt={} revision={} phase={:?} code={} message={}",
            receipt.attempt_id, revision, rejected.phase, rejected.code, rejected.message
        )],
        ReceiptState::Terminal(TerminalOutcome::Superseded(superseded)) => {
            let reason = match superseded.reason {
                SupersessionReason::Replaced => "replaced",
                SupersessionReason::Cancelled => "cancelled",
            };
            vec![format!(
                "SUPERSEDED attempt={} revision={} reason={} by_revision={}",
                receipt.attempt_id,
                revision,
                reason,
                superseded
                    .by_revision
                    .map_or_else(|| "none".into(), |revision| revision.to_string())
            )]
        }
        ReceiptState::Terminal(TerminalOutcome::Partial(partial)) => {
            let mut lines = vec![format!(
                "PARTIAL attempt={} revision={} phase={:?} code={} fenced={} rollback={:?}",
                receipt.attempt_id,
                revision,
                partial.phase,
                partial.code,
                partial.fenced,
                partial.rollback
            )];
            for component in &partial.components {
                lines.push(format!(
                    "  component={} action={} state={:?}",
                    component.path, component.action, component.state
                ));
            }
            lines.push(
                "  recovery: the runtime keeps running; fix the cause and reload to reconcile"
                    .into(),
            );
            lines
        }
    };
    for diagnostic in &receipt.diagnostics {
        lines.push(format!(
            "  diagnostic severity={:?} code={} component={} message={}",
            diagnostic.severity,
            diagnostic.code,
            diagnostic.component_path.as_deref().unwrap_or("none"),
            diagnostic.message
        ));
        if let Some(span) = &diagnostic.source_span {
            lines.push(format!(
                "  source={} line={} column={} end_line={} end_column={}",
                span.source, span.line, span.column, span.end_line, span.end_column
            ));
        }
    }
    lines
}

fn require_applied(receipt: MutationReceipt) -> Result<MutationReceipt> {
    match &receipt.state {
        ReceiptState::Terminal(TerminalOutcome::Applied(_)) => Ok(receipt),
        ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) => {
            anyhow::bail!(
                "attempt {} was rejected [{}]: {}; correct the cause before retrying as a new attempt",
                receipt.attempt_id,
                rejected.code,
                rejected.message
            );
        }
        ReceiptState::Terminal(TerminalOutcome::Superseded(superseded)) => anyhow::bail!(
            "attempt {} was superseded ({:?}); only the replacing or newly submitted attempt can establish terminal truth",
            receipt.attempt_id,
            superseded.reason
        ),
        ReceiptState::Terminal(TerminalOutcome::Partial(partial)) => anyhow::bail!(
            "attempt {} is Partial [{}]; it is not success. The runtime keeps running; fix the cause and reload to reconcile",
            receipt.attempt_id,
            partial.code
        ),
        state => anyhow::bail!(
            "attempt {} is still pending at {state:?}; queue admission is not application",
            receipt.attempt_id
        ),
    }
}

fn cli_submission(
    handle: &vibelang_core::RuntimeHandle,
    source: &std::path::Path,
    mode: CliMode,
    kind: MutationKind,
    supersession: SupersessionPolicy,
    operation: &str,
) -> Result<Submission> {
    let source = source.to_string_lossy().into_owned();
    let material = RequestMaterial::new(
        &("compat.vibelang.v1", "cli", operation, source.as_str()),
        Some(&("compat.vibelang.v1", "cli", operation, source.as_str())),
    )?;
    Ok(Submission {
        kind,
        source: MutationSource::Cli {
            mode,
            source: Some(source),
        },
        caller_namespace: "compat.vibelang.v1.local".into(),
        idempotency_key: None,
        require_idempotency_key: false,
        retry_epoch: Some(handle.mutation_status().runtime_epoch),
        expected_revision: None,
        atomicity: Atomicity::BestEffort,
        supersession,
        material,
    })
}

async fn submit_cli_mutation(
    handle: &vibelang_core::RuntimeHandle,
    source: &std::path::Path,
    mode: CliMode,
    message: Message,
    kind: MutationKind,
    supersession: SupersessionPolicy,
) -> Result<TrackedMutation> {
    let operation = message.operation().to_lowercase();
    let submission = cli_submission(handle, source, mode, kind, supersession, &operation)?;
    let (send, updates) = mpsc::unbounded_channel();
    let reply_sink = MutationReplySink::new(move |receipt| {
        let _ = send.send(receipt);
    });
    match handle
        .submit_with_sinks(
            message,
            submission,
            reply_sink,
            MutationEventSink::default(),
        )
        .await
    {
        Ok(initial_receipt) => Ok(TrackedMutation {
            initial_receipt,
            updates,
            runtime: Some(handle.clone()),
        }),
        Err(error) => {
            let mut updates = updates;
            let mut latest = None;
            while let Ok(receipt) = updates.try_recv() {
                latest = Some(receipt);
            }
            if let Some(receipt) = latest {
                print_receipt(&receipt);
                anyhow::bail!(
                    "mutation admission failed for attempt {}: {}",
                    receipt.attempt_id,
                    error
                );
            }
            Err(error.into())
        }
    }
}

fn begin_cli_reload(
    handle: &vibelang_core::RuntimeHandle,
    source: &std::path::Path,
    mode: CliMode,
) -> Result<PendingCliMutation> {
    let origin = match mode {
        CliMode::Startup => CandidateOrigin::ScriptFile,
        CliMode::Watch => CandidateOrigin::WatchReload,
        CliMode::EvalServer => CandidateOrigin::HttpEval,
    };
    let supersession = match mode {
        CliMode::Watch => SupersessionPolicy::ReplacePending {
            key: source.to_string_lossy().into_owned(),
        },
        CliMode::Startup | CliMode::EvalServer => SupersessionPolicy::Fifo,
    };
    let submission = cli_submission(
        handle,
        source,
        mode,
        MutationKind::Candidate { origin },
        supersession,
        "apply",
    )?;
    let (send, updates) = mpsc::unbounded_channel();
    let reply_sink = MutationReplySink::new(move |receipt| {
        let _ = send.send(receipt);
    });
    let attempt = handle.begin_attempt(submission, reply_sink, MutationEventSink::default())?;
    Ok(PendingCliMutation {
        attempt,
        updates,
        versioned_source: false,
    })
}

async fn submit_cli_reload_attempt(
    handle: &vibelang_core::RuntimeHandle,
    pending: PendingCliMutation,
    state: impl Into<ReloadMessage>,
) -> Result<TrackedMutation> {
    let PendingCliMutation {
        attempt,
        mut updates,
        ..
    } = pending;
    let initial_receipt = match handle
        .submit_attempt(Message::from(state.into()), attempt)
        .await
    {
        Ok(receipt) => receipt,
        Err(error) => {
            let mut latest = None;
            while let Ok(receipt) = updates.try_recv() {
                latest = Some(receipt);
            }
            if let Some(receipt) = latest {
                print_receipt(&receipt);
                let message = format!(
                    "mutation admission failed for attempt {}: {}",
                    receipt.attempt_id, error
                );
                // Keep the typed error in the chain: the watch loop decides
                // from it whether the runtime is gone.
                return Err(anyhow::Error::from(error).context(message));
            }
            return Err(error.into());
        }
    };
    Ok(TrackedMutation {
        initial_receipt,
        updates,
        runtime: Some(handle.clone()),
    })
}

/// Whether a watch-mode failure means the runtime can no longer take
/// submissions. Only a closed runtime queue qualifies; timeouts, a full queue,
/// a dropped receipt stream and backend failures leave the runtime reachable.
fn watch_runtime_gone(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<vibelang_core::Error>(),
            Some(vibelang_core::Error::ChannelClosed)
        )
    })
}

/// The watch loop keeps watching after every reload outcome (Applied,
/// Rejected, Superseded, Partial, or an attempt that never reached terminal
/// truth). It stops only when the runtime is gone.
fn watch_should_continue(outcome: &Result<MutationReceipt>) -> bool {
    match outcome {
        Ok(_) => true,
        Err(error) => !watch_runtime_gone(error),
    }
}

/// One log line for a finished watch reload.
fn watch_outcome_report(outcome: &Result<MutationReceipt>) -> String {
    let receipt = match outcome {
        Ok(receipt) => receipt,
        Err(error) if watch_runtime_gone(error) => {
            return format!("Watch stopped: the runtime is gone: {error:#}");
        }
        Err(error) => {
            return format!(
                "Reload did not reach a terminal result: {error:#}; the runtime keeps running; continuing to watch, save again to retry"
            );
        }
    };
    match &receipt.state {
        ReceiptState::Terminal(TerminalOutcome::Applied(_)) => format!(
            "Reload applied at revision {}",
            receipt
                .revision
                .map_or_else(|| "none".into(), |revision| revision.to_string())
        ),
        ReceiptState::Terminal(TerminalOutcome::Partial(partial)) => {
            let failed: Vec<String> = partial
                .components
                .iter()
                .filter(|component| {
                    !matches!(
                        component.state,
                        vibelang_core::mutation::ComponentState::Applied
                    )
                })
                .map(|component| {
                    format!(
                        "{} ({} {:?})",
                        component.path, component.action, component.state
                    )
                })
                .collect();
            format!(
                "Reload attempt {} is Partial [{}] in phase {:?}; failed components: {}; the runtime keeps running; continuing to watch, fix the cause and save to reconcile",
                receipt.attempt_id,
                partial.code,
                partial.phase,
                if failed.is_empty() {
                    "none reported".to_string()
                } else {
                    failed.join(", ")
                }
            )
        }
        ReceiptState::Terminal(TerminalOutcome::Rejected(_))
        | ReceiptState::Terminal(TerminalOutcome::Superseded(_)) => format!(
            "Reload attempt {} was not applied; continuing to watch for a corrected change",
            receipt.attempt_id
        ),
        state => format!(
            "Reload attempt {} returned without a terminal result ({state:?}); continuing to watch",
            receipt.attempt_id
        ),
    }
}

fn cli_script_failure(error: &RhaiError) -> (FailurePhase, &'static str) {
    match error {
        RhaiError::Io(_) => (FailurePhase::Decode, "script_read_failed"),
        RhaiError::Parse(_) => (FailurePhase::Parse, "script_parse_failed"),
        RhaiError::Language(_) => (FailurePhase::Decode, "language_contract_rejected"),
        RhaiError::Foundation(_) => (FailurePhase::Validate, "candidate_validation_failed"),
        RhaiError::Script(_) | RhaiError::Runtime(_) => {
            (FailurePhase::Evaluate, "script_evaluation_failed")
        }
    }
}

fn record_cli_evaluation_effect(pending: &mut PendingCliMutation, mode: CliMode) -> Result<()> {
    let path = match mode {
        CliMode::Startup => "cli/startup/evaluation",
        CliMode::Watch => "cli/watch/evaluation",
        CliMode::EvalServer => "http/eval/evaluation",
    };
    pending.attempt.record_uncertain_effect(
        path,
        "evaluate",
        "eager_evaluation_effects_possible",
        "script evaluation may have invoked eager extensions or a synthdef deployment callback",
    )?;
    Ok(())
}

fn finish_cli_evaluation_failure(
    handle: &vibelang_core::RuntimeHandle,
    mut pending: PendingCliMutation,
    mode: CliMode,
    error: &RhaiError,
) -> Result<TrackedMutation> {
    let (phase, code) = cli_script_failure(error);
    if !pending.versioned_source && !error.definitely_no_effect() {
        record_cli_evaluation_effect(&mut pending, mode)?;
    }
    let source = match &pending.attempt.receipt().request.source {
        MutationSource::Cli {
            source: Some(path), ..
        } => path.as_str(),
        _ => "<eval>",
    };
    let span = error.source_span(source);
    let PendingCliMutation {
        attempt, updates, ..
    } = pending;
    let receipt =
        handle.finish_attempt_failure_at(attempt, phase, code, error.to_string(), span)?;
    Ok(TrackedMutation {
        initial_receipt: receipt,
        updates,
        runtime: Some(handle.clone()),
    })
}

fn finish_cli_attempt_failure(
    handle: &vibelang_core::RuntimeHandle,
    pending: PendingCliMutation,
    phase: FailurePhase,
    code: impl Into<String>,
    message: impl Into<String>,
) -> Result<TrackedMutation> {
    let PendingCliMutation {
        attempt, updates, ..
    } = pending;
    let receipt = handle.finish_attempt_failure(attempt, phase, code, message)?;
    Ok(TrackedMutation {
        initial_receipt: receipt,
        updates,
        runtime: Some(handle.clone()),
    })
}

fn cli_sync_failure(error: &vibelang_core::Error) -> &'static str {
    match error {
        vibelang_core::Error::SyncTimeout => "sync_timeout",
        vibelang_core::Error::AcknowledgementLost => "acknowledgement_lost",
        vibelang_core::Error::ChannelClosed => "queue_closed",
        vibelang_core::Error::ChannelFull => "queue_full",
        vibelang_core::Error::RuntimeFenced(_) => "runtime_fenced",
        _ => "backend_sync_failed",
    }
}

async fn submit_cli_command(
    handle: &vibelang_core::RuntimeHandle,
    source: &std::path::Path,
    message: Message,
) -> Result<TrackedMutation> {
    let kind = MutationKind::Command {
        domain: message.domain(),
        operation: message.operation().to_lowercase(),
    };
    submit_cli_mutation(
        handle,
        source,
        CliMode::Startup,
        message,
        kind,
        SupersessionPolicy::Fifo,
    )
    .await
}

/// VibeLang CLI - A music livecoding language
#[derive(Parser)]
#[command(name = "vibe", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Script file to run (shorthand for `vibe run <file>`)
    file: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run a .vibe script
    Run {
        /// The .vibe file to run
        file: PathBuf,

        /// Disable watching for file changes (watch is enabled by default)
        #[arg(long)]
        no_watch: bool,

        /// Disable HTTP API server (API is enabled by default)
        #[arg(long)]
        #[cfg_attr(not(feature = "api"), arg(hide = true))]
        no_api: bool,

        /// HTTP API server port (default: 1606)
        #[arg(long, default_value = "1606")]
        #[cfg_attr(not(feature = "api"), arg(hide = true))]
        api_port: u16,

        /// HTTP API bind address (default: 127.0.0.1; use 0.0.0.0 to expose on all interfaces)
        #[arg(long, default_value = "127.0.0.1", value_name = "ADDR")]
        #[cfg_attr(not(feature = "api"), arg(hide = true))]
        api_bind: std::net::IpAddr,

        /// Allow code sent to the HTTP /eval endpoint to use fs/exec/net extensions
        /// (by default /eval runs sandboxed even when the local script has them)
        #[arg(long)]
        #[cfg_attr(not(feature = "api"), arg(hide = true))]
        api_allow_extensions: bool,

        /// Join an Ableton Link session at startup (tempo, phase and
        /// start/stop follow Bitwig/Live/any Link peer on the LAN)
        #[arg(long)]
        #[cfg_attr(not(feature = "link"), arg(hide = true))]
        link: bool,

        /// Ableton Link quantum in beats (bar length used for phase alignment)
        #[arg(long, value_name = "BEATS")]
        #[cfg_attr(not(feature = "link"), arg(hide = true))]
        link_quantum: Option<f64>,

        /// Include paths for imports
        #[arg(short = 'I', long = "include")]
        include_paths: Vec<PathBuf>,

        /// SuperCollider server address
        #[arg(long, default_value = "127.0.0.1:57110")]
        scsynth_addr: String,

        /// Don't start scsynth automatically
        #[arg(long)]
        no_boot: bool,

        /// Don't auto-connect JACK/PipeWire ports to system audio output
        #[arg(long)]
        no_jack_connect: bool,

        /// Manually specify JACK/PipeWire output ports to connect to (for audio output).
        /// Format: comma-separated list of ports, one per output channel.
        /// Example: "Device:playback_FL,Device:playback_FR"
        /// Use `pw-link -i` or `jack_lsp` to list available input ports.
        #[arg(long, value_name = "PORTS")]
        jack_connect_to: Option<String>,

        /// Manually specify JACK/PipeWire input ports to connect from (for audio input).
        /// Format: comma-separated list of ports, one per input channel.
        /// Example: "Device:capture_1,Device:capture_2,Device:capture_3,Device:capture_4"
        /// Use `pw-link -o` or `jack_lsp` to list available output ports.
        #[arg(long, value_name = "PORTS")]
        jack_connect_from: Option<String>,

        /// Audio device name (e.g., "default", "hw:0", "Focusrite USB ASIO")
        #[arg(long)]
        device: Option<String>,

        /// Sample rate (e.g., 44100, 48000, 96000). 0 = hardware default.
        #[arg(long, default_value = "0")]
        sample_rate: u32,

        /// Number of input channels (default: 2)
        #[arg(long)]
        input_channels: Option<u32>,

        /// Number of output channels (default: 2)
        #[arg(long)]
        output_channels: Option<u32>,

        /// Startup profile with explicit audio links and readiness requirements
        #[arg(long, value_name = "FILE")]
        profile: Option<PathBuf>,

        /// Delay all MIDI output by the audio output latency so MIDI and
        /// audio leave the machine aligned: `auto` (measured from the JACK/
        /// PipeWire playback latency of scsynth's output ports, measured once
        /// before transport starts and then followed), `off` (alias `none`),
        /// or a fixed value in milliseconds (e.g. `12.5` or `12.5ms`; values
        /// above 500 ms are clamped to 500 ms with a warning)
        #[arg(long, value_name = "auto|off|MS", default_value = "auto")]
        midi_latency: vibelang_core::MidiLatencySetting,

        /// Wait up to SECS before transport starts for scsynth's outputs to be
        /// wired to hardware by an external patcher (with `--no-jack-connect`)
        /// and for the measured output latency to settle, so audio and MIDI
        /// devices start on the same beat. Needs `--midi-latency auto`.
        #[arg(long, value_name = "SECS", default_value_t = 0.0)]
        wait_outputs: f64,

        /// Disable all script extensions (filesystem, exec, networking)
        #[arg(long)]
        #[cfg_attr(not(feature = "extensions"), arg(hide = true))]
        no_extensions: bool,

        /// Disable filesystem extension (read_file, write_file, etc.)
        #[arg(long)]
        #[cfg_attr(not(feature = "ext-fs"), arg(hide = true))]
        no_fs: bool,

        /// Disable shell command execution extension
        #[arg(long)]
        #[cfg_attr(not(feature = "ext-exec"), arg(hide = true))]
        no_exec: bool,

        /// Disable networking extension (HTTP fetch)
        #[arg(long)]
        #[cfg_attr(not(feature = "ext-net"), arg(hide = true))]
        no_net: bool,

        /// Base directory for filesystem sandboxing (restricts file operations to this directory)
        #[arg(long)]
        #[cfg_attr(not(feature = "ext-fs"), arg(hide = true))]
        fs_sandbox: Option<String>,
    },

    /// Render a .vibescore file to audio
    Render {
        /// Input .vibescore file
        score_file: PathBuf,

        /// Output audio file
        output: PathBuf,

        /// Output format (wav, mp3, flac, ogg)
        #[arg(short, long)]
        format: Option<String>,

        /// Sample rate (default: 48000)
        #[arg(short, long, default_value = "48000")]
        sample_rate: u32,

        /// Bit depth (16, 24, 32)
        #[arg(short, long, default_value = "24")]
        bit_depth: u8,
    },

    /// List available MIDI devices
    #[cfg(feature = "midi")]
    Devices,

    /// Start the Language Server Protocol server (for IDE integration)
    #[cfg(feature = "lsp")]
    Lsp,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Handle shorthand: `vibe file.vibe` -> `vibe run file.vibe`
    let command = if let Some(file) = cli.file {
        Commands::Run {
            file,
            no_watch: false,
            no_api: false,
            no_jack_connect: false,
            jack_connect_to: None,
            jack_connect_from: None,
            api_port: 1606,
            api_bind: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            api_allow_extensions: false,
            link: false,
            link_quantum: None,
            include_paths: Vec::new(),
            scsynth_addr: "127.0.0.1:57110".to_string(),
            no_boot: false,
            device: None,
            sample_rate: 0,
            input_channels: None,
            output_channels: None,
            profile: None,
            midi_latency: vibelang_core::MidiLatencySetting::Auto,
            wait_outputs: 0.0,
            no_extensions: false,
            no_fs: false,
            no_exec: false,
            no_net: false,
            fs_sandbox: None,
        }
    } else {
        cli.command.unwrap_or_else(|| {
            eprintln!("Usage: vibe <file.vibe> or vibe <command>");
            eprintln!("Try 'vibe --help' for more information.");
            std::process::exit(1);
        })
    };

    match command {
        Commands::Run {
            file,
            no_watch,
            no_api,
            api_port,
            api_bind,
            api_allow_extensions,
            link,
            link_quantum,
            include_paths,
            scsynth_addr,
            no_boot,
            no_jack_connect,
            jack_connect_to,
            jack_connect_from,
            device,
            sample_rate,
            input_channels,
            output_channels,
            profile,
            midi_latency,
            wait_outputs,
            no_extensions,
            no_fs,
            no_exec,
            no_net,
            fs_sandbox,
        } => {
            // Build extension config
            let ext_config =
                build_extension_config(no_extensions, no_fs, no_exec, no_net, fs_sandbox);

            let watch = !no_watch;
            let api = !no_api;
            run_simple_mode(
                file,
                watch,
                api,
                api_port,
                api_bind,
                api_allow_extensions,
                link,
                link_quantum,
                include_paths,
                scsynth_addr,
                no_boot,
                no_jack_connect,
                jack_connect_to,
                jack_connect_from,
                device,
                sample_rate,
                input_channels,
                output_channels,
                profile,
                midi_latency,
                wait_outputs,
                ext_config,
            )
            .await
        }
        Commands::Render {
            score_file,
            output,
            format,
            sample_rate,
            bit_depth,
        } => render::render(render::RenderArgs {
            score_file,
            output,
            format,
            sample_rate,
            bit_depth,
        }),
        #[cfg(feature = "midi")]
        Commands::Devices => {
            list_midi_devices();
            Ok(())
        }
        #[cfg(feature = "lsp")]
        Commands::Lsp => {
            // Validate imported definitions without opening an audio connection.
            vibelang_dsp::set_deploy_callback(|_| Ok(()));
            vibelang_lsp::run_lsp_server().await
        }
    }
}

fn managed_scsynth_port(address: &str) -> Result<u16> {
    if let Some(("127.0.0.1" | "localhost", port)) = address.rsplit_once(':') {
        if let Ok(port) = port.parse::<u16>() {
            if port != 0 {
                return Ok(port);
            }
        }
    }
    anyhow::bail!(
        "Unsupported managed scsynth address '{address}'. Use 127.0.0.1:PORT or localhost:PORT \
         with a nonzero port, or use --no-boot to attach to an external server"
    )
}

#[cfg(test)]
mod managed_scsynth_tests {
    use super::*;

    #[test]
    fn managed_endpoint_requires_an_explicit_loopback_port() {
        assert_eq!(managed_scsynth_port("127.0.0.1:57110").unwrap(), 57110);
        assert_eq!(managed_scsynth_port("localhost:49152").unwrap(), 49152);
        for address in [
            "127.0.0.1:0",
            "127.0.0.1",
            "localhost:65536",
            "[::1]:57110",
            "0.0.0.0:57110",
            "other-host:57110",
        ] {
            let error = managed_scsynth_port(address).unwrap_err().to_string();
            assert!(
                error.contains(address) && error.contains("--no-boot"),
                "{error}"
            );
        }
    }
}

/// Run in simple mode (no TUI, just console output)
#[allow(clippy::too_many_arguments)]
async fn run_simple_mode(
    file: PathBuf,
    watch: bool,
    #[allow(unused_variables)] api: bool,
    #[allow(unused_variables)] api_port: u16,
    #[allow(unused_variables)] api_bind: std::net::IpAddr,
    #[allow(unused_variables)] api_allow_extensions: bool,
    link: bool,
    link_quantum: Option<f64>,
    include_paths: Vec<PathBuf>,
    scsynth_addr: String,
    no_boot: bool,
    no_jack_connect: bool,
    jack_connect_to: Option<String>,
    jack_connect_from: Option<String>,
    device: Option<String>,
    sample_rate: u32,
    requested_input_channels: Option<u32>,
    requested_output_channels: Option<u32>,
    profile_path: Option<PathBuf>,
    midi_latency: vibelang_core::MidiLatencySetting,
    wait_outputs: f64,
    ext_config: ExtensionSettings,
) -> Result<()> {
    // Initialize logging - uses RUST_LOG env var.
    //
    // With RUST_LOG unset the env filter is empty, which silences *every*
    // level — including the `error!` a failed hot reload emits, so a broken
    // script looked like a successful one. Default to `warn` so real
    // failures are visible out of the box; RUST_LOG still overrides.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();

    let profile_path =
        match startup_profile::StartupProfile::resolve_path(&file, profile_path.as_deref()) {
            Ok(path) => path,
            Err(error) => {
                eprintln!("FAILED {error:#}");
                return Err(error);
            }
        };
    let startup_profile = match profile_path.as_deref() {
        Some(path) => match startup_profile::StartupProfile::load(path) {
            Ok(profile) => Some(profile),
            Err(error) => {
                eprintln!("FAILED {error:#}");
                return Err(error);
            }
        },
        None => None,
    };
    let (input_channels, output_channels) = if let Some(profile) = &startup_profile {
        match profile.resolve_channel_counts(requested_input_channels, requested_output_channels) {
            Ok(counts) => counts,
            Err(error) => {
                eprintln!("{error}");
                return Err(error);
            }
        }
    } else {
        (
            requested_input_channels.unwrap_or(2),
            requested_output_channels.unwrap_or(2),
        )
    };
    let device = if let Some(profile) = &startup_profile {
        match profile.resolve_device(device) {
            Ok(device) => device,
            Err(error) => {
                eprintln!("{error}");
                return Err(error);
            }
        }
    } else {
        device
    };
    if startup_profile.is_some() && (jack_connect_to.is_some() || jack_connect_from.is_some()) {
        let error = anyhow::anyhow!(
            "FAILED --profile cannot be combined with --jack-connect-to or --jack-connect-from"
        );
        eprintln!("{error}");
        return Err(error);
    }
    if let Some(profile) = &startup_profile {
        let missing = profile.inactive_required_services();
        if !missing.is_empty() {
            eprintln!("WAITING profile '{}'", profile.name);
            for cause in missing {
                eprintln!("  required: {cause}");
            }
            anyhow::bail!("required startup services are unavailable; Transport Start withheld");
        }
    }

    // Setup shutdown signal
    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();
    ctrlc::set_handler(move || {
        info!("Received Ctrl+C or termination signal, shutting down...");
        r.store(false, Ordering::SeqCst);
    })?;

    // Start or connect to scsynth
    let (process, managed_backend) = if no_boot {
        info!("Connecting to scsynth at {}", scsynth_addr);
        (None, None)
    } else {
        let port = managed_scsynth_port(&scsynth_addr)?;
        info!("Starting managed scsynth at 127.0.0.1:{port}...");
        let profile_output_destinations = startup_profile
            .as_ref()
            .filter(|profile| profile.manages_links())
            .map(startup_profile::StartupProfile::output_destinations);
        let profile_input_sources = startup_profile
            .as_ref()
            .filter(|profile| profile.manages_links())
            .map(startup_profile::StartupProfile::input_sources);
        let mut config = ScsynthConfig::default()
            .port(port)
            .auto_connect_jack(!no_jack_connect && startup_profile.is_none())
            .sample_rate(sample_rate)
            .input_channels(input_channels)
            .output_channels(output_channels)
            .verbose(true); // Enable verbose mode for debugging
        if let Some(dev) = &device {
            config = config.device(dev);
        }
        // Parse manual JACK output connection targets if specified
        if let Some(ref targets) = profile_output_destinations {
            config = config.jack_connect_outputs(targets.clone());
        } else if let Some(ref targets) = jack_connect_to {
            let ports: Vec<String> = targets.split(',').map(|s| s.trim().to_string()).collect();
            if ports.is_empty() || ports.iter().any(|p| p.is_empty()) {
                anyhow::bail!(
                    "Invalid --jack-connect-to format. Expected comma-separated port names, got: {}",
                    targets
                );
            }
            config = config.jack_connect_outputs(ports);
        }
        // Parse manual JACK input connection sources if specified
        if let Some(ref sources) = profile_input_sources {
            config = config.jack_connect_inputs(sources.clone());
        } else if let Some(ref sources) = jack_connect_from {
            let ports: Vec<String> = sources.split(',').map(|s| s.trim().to_string()).collect();
            if ports.is_empty() || ports.iter().any(|p| p.is_empty()) {
                anyhow::bail!(
                    "Invalid --jack-connect-from format. Expected comma-separated port names, got: {}",
                    sources
                );
            }
            config = config.jack_connect_inputs(ports);
        }
        let mut process = ScsynthProcess::spawn(config)
            .with_context(|| format!("Failed to start managed scsynth at 127.0.0.1:{port}"))?;
        let backend = process.connect(SCSYNTH_STARTUP_TIMEOUT, &running).await?;

        // Handle JACK port connections
        let externally_managed_links = startup_profile
            .as_ref()
            .is_some_and(|profile| !profile.manages_links());
        if !externally_managed_links {
            if no_jack_connect
                && startup_profile.is_none()
                && jack_connect_to.is_none()
                && jack_connect_from.is_none()
            {
                // Disconnect all ports that scsynth's JACK driver may have auto-connected
                process.disconnect_all_jack_ports();
            } else {
                // Auto-connect or use manual targets
                process.auto_connect_jack_ports();
            }
        }

        (Some(process), Some(backend))
    };

    // MIDI output latency compensation (see vibelang_core::midi_latency).
    vibelang_core::MidiLatencyCompensation::global().set(midi_latency);
    #[cfg(all(feature = "jack-latency", unix))]
    let _latency_monitor = (midi_latency == vibelang_core::MidiLatencySetting::Auto).then(|| {
        vibelang_core::midi_latency::JackLatencyMonitor::spawn(
            process
                .as_ref()
                .and_then(ScsynthProcess::jack_client_name)
                .or(device.as_deref())
                .unwrap_or("SuperCollider"),
            vibelang_core::MidiLatencyCompensation::global(),
        )
    });

    if let Some(profile) = &startup_profile {
        let report = match profile.wait_for_readiness() {
            Ok(report) => report,
            Err(error) => {
                eprintln!("WAITING profile '{}': {error:#}", profile.name);
                anyhow::bail!("startup readiness probe failed; Transport Start withheld");
            }
        };
        if !report.allow_transport_start {
            eprintln!("{}", report.format_status(&profile.name));
            anyhow::bail!("startup readiness gate blocked Transport Start");
        }
        println!("{}", profile.format_mapping(report.state));
        if !report.optional_missing.is_empty() {
            eprintln!("{}", report.format_status(&profile.name));
        }
    }

    let backend = match managed_backend {
        Some(backend) => backend,
        None => ScsynthBackend::connect(&scsynth_addr)
            .await
            .context("Failed to connect to scsynth")?,
    };
    if process.is_some() && !running.load(Ordering::SeqCst) {
        return Ok(());
    }

    // Create runtime — thread the actual scsynth -i/-o channel counts in so
    // the audio bus allocator starts past the hardware I/O block instead of
    // colliding with hardware input buses on setups with >16 hardware buses.
    let mut runtime = Runtime::new_with_audio_config(backend, output_channels, input_channels);
    // The script is loaded before the transport starts: its beat 0 waits for it.
    runtime.hold_until_transport_start();
    let handle = runtime.handle();
    // Kept past the runtime move so every reload can ask the server whether
    // the graph it just built is whole (see `settle_and_report`).
    let integrity_backend = runtime.backend().clone();

    // Set up metering callback to receive SendTrig messages from link synths
    setup_metering(runtime.backend(), runtime.state().clone());

    // Looper input-activity reports (auto-start / silence-close for audio loopers).
    setup_looper_activity(runtime.backend(), runtime.looper_activity_sender());

    // Set up node tracking callback to remove ended nodes from voice state
    // This prevents "node not found" errors when synths free themselves via doneAction=2
    setup_node_tracking(runtime.backend(), runtime.state().clone());

    // Load built-in synthdefs
    info!("Loading built-in synthdefs...");
    runtime
        .load_builtins()
        .await
        .context("Failed to load built-in synthdefs")?;

    // Set up deploy callback for custom synthdefs defined in scripts
    let deploy_handle = handle.clone();
    vibelang_dsp::set_deploy_callback(move |bytes| {
        let name = extract_synthdef_name(&bytes).unwrap_or_else(|| "unknown".to_string());
        tracing::debug!(
            "Deploy callback: queuing synthdef '{}' ({} bytes)",
            name,
            bytes.len()
        );
        deploy_handle
            .try_send(vibelang_core::Message::SynthDef(
                vibelang_core::SynthDefMessage::Load { name, data: bytes },
            ))
            .map_err(|e| {
                tracing::error!("Deploy callback: failed to queue synthdef: {}", e);
                e.to_string()
            })
    });

    // Get state handle before spawning runtime (needed for HTTP API)
    let state_handle = runtime.state().clone();
    let buffer_ids = state_handle.read().await.buffer_ids.clone();

    // Spawn the MIDI dispatcher task. It owns the latest compiled AST + script
    // FnPtr callback map, and invokes the right closure for each runtime-emitted
    // MidiEventNotification. Captured `running` flag drives shutdown.
    #[cfg(feature = "midi")]
    let midi_dispatch_tx = {
        let dispatcher_engine = Arc::new(make_dispatcher_engine());
        midi_dispatcher::spawn(
            dispatcher_engine,
            runtime.midi_callback_receiver(),
            running.clone(),
        )
    };

    // Start HTTP API server if requested (before spawning runtime task since runtime is moved)
    #[cfg(feature = "api")]
    if api {
        // Create eval channel for code evaluation
        let (eval_tx, eval_rx) = std::sync::mpsc::channel::<vibelang_http::EvalJob>();

        let api_handle = handle.clone();
        let api_state = state_handle.clone();
        tokio::spawn(async move {
            vibelang_http::start_server(api_handle, api_state, api_bind, api_port, Some(eval_tx))
                .await;
        });
        info!("HTTP API server started on {}:{}", api_bind, api_port);

        // Spawn eval handler task. Code from the /eval endpoint runs without
        // fs/exec/net extensions unless --api-allow-extensions is set, even
        // when the local script has them enabled.
        let eval_include_paths = include_paths.clone();
        let eval_ext_config = if api_allow_extensions {
            ext_config.clone()
        } else {
            if ext_config.filesystem || ext_config.exec || ext_config.networking {
                info!(
                    "HTTP /eval runs sandboxed (no fs/exec/net extensions); \
                     pass --api-allow-extensions to enable them"
                );
            }
            ExtensionSettings::default()
        };
        let eval_handle = handle.clone();
        let eval_buffer_ids = buffer_ids.clone();
        // The HTTP layer hands jobs over a std channel. A blocking `recv()`
        // must not run on a tokio worker: answering a job wakes the waiting
        // HTTP handler into that worker's LIFO slot, which other workers
        // cannot steal, and the next `recv()` then blocks the worker with
        // the handler stuck behind it. Forward from a dedicated thread.
        let (eval_job_tx, mut eval_job_rx) =
            tokio::sync::mpsc::unbounded_channel::<vibelang_http::EvalJob>();
        std::thread::Builder::new()
            .name("http-eval-rx".into())
            .spawn(move || {
                while let Ok(job) = eval_rx.recv() {
                    if eval_job_tx.send(job).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn HTTP eval receiver thread");
        tokio::spawn(async move {
            while let Some(job) = eval_job_rx.recv().await {
                let vibelang_http::EvalJob {
                    code,
                    mut attempt,
                    latest_receipt,
                    response_tx,
                } = job;
                let result = if !attempt.is_active() {
                    vibelang_http::EvalResult {
                        success: false,
                        result: None,
                        error: Some("evaluation attempt was completed before dispatch".into()),
                        receipt: Some(attempt.receipt().clone()),
                    }
                } else if vibelang_rhai::select_language(&code).ok()
                    == Some(vibelang_rhai::LanguageVersion::V2)
                {
                    match ScriptEngine::for_runtime(&eval_handle) {
                        Ok(mut engine) => {
                            for path in &eval_include_paths {
                                engine.add_import_path(path.clone());
                            }
                            match engine
                                .evaluate_and_submit_versioned(&code, &eval_handle, attempt)
                                .await
                            {
                                Ok(receipt) => vibelang_http::EvalResult {
                                    success: matches!(
                                        receipt.state,
                                        ReceiptState::Accepted { .. }
                                            | ReceiptState::Terminal(TerminalOutcome::Applied(_))
                                    ),
                                    result: Some(
                                        "Versioned source submitted; inspect terminal receipt"
                                            .into(),
                                    ),
                                    error: None,
                                    receipt: Some(receipt),
                                },
                                Err(error) => vibelang_http::EvalResult {
                                    success: false,
                                    result: None,
                                    error: Some(error.to_string()),
                                    receipt: latest_receipt.lock().ok().and_then(|r| r.clone()),
                                },
                            }
                        }
                        Err(error) => {
                            let receipt = eval_handle
                                .finish_attempt_failure(
                                    attempt,
                                    FailurePhase::Validate,
                                    "source_engine_identity",
                                    error.to_string(),
                                )
                                .ok();
                            vibelang_http::EvalResult {
                                success: false,
                                result: None,
                                error: Some(error.to_string()),
                                receipt,
                            }
                        }
                    }
                } else {
                    match evaluate_code(&code, &eval_include_paths, &eval_ext_config, &eval_buffer_ids) {
                        Ok(state) => {
                            match attempt.record_uncertain_effect(
                                "http/eval/evaluation",
                                "evaluate",
                                "eager_evaluation_effects_possible",
                                "HTTP script evaluation may have invoked enabled eager extensions or a synthdef deployment callback",
                            ) {
                                Ok(()) => {
                                    let submission_result = eval_handle
                                        .submit_attempt(
                                            ReloadMessage::Apply { state }.into(),
                                            attempt,
                                        )
                                        .await;
                                    let receipt = match submission_result {
                                        Ok(receipt) => Some(receipt),
                                        Err(_) => latest_receipt
                                            .lock()
                                            .ok()
                                            .and_then(|latest| latest.clone())
                                            .filter(|receipt| receipt.state.is_terminal()),
                                    };
                                    match receipt {
                                        Some(receipt) => vibelang_http::EvalResult {
                                            success: true,
                                            result: Some(
                                                "Code evaluated and submitted".to_string(),
                                            ),
                                            error: None,
                                            receipt: Some(receipt),
                                        },
                                        None => vibelang_http::EvalResult {
                                            success: false,
                                            result: None,
                                            error: Some(
                                                "Evaluation succeeded but mutation dispatch failed without a canonical receipt"
                                                    .to_string(),
                                            ),
                                            receipt: None,
                                        },
                                    }
                                }
                                Err(error) => {
                                    let message = format!(
                                        "failed to account for HTTP evaluation effects: {error}"
                                    );
                                    let receipt = eval_handle
                                        .finish_attempt_failure(
                                            attempt,
                                            FailurePhase::Evaluate,
                                            "evaluation_effect_accounting_failed",
                                            message.clone(),
                                        )
                                        .ok()
                                        .or_else(|| {
                                            latest_receipt
                                                .lock()
                                                .ok()
                                                .and_then(|latest| latest.clone())
                                        });
                                    vibelang_http::EvalResult {
                                        success: false,
                                        result: None,
                                        error: Some(message),
                                        receipt,
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            let (phase, code) = cli_script_failure(&error);
                            let message = error.to_string();
                            let effect_error = if error.definitely_no_effect() {
                                None
                            } else {
                                attempt
                                    .record_uncertain_effect(
                                        "http/eval/evaluation",
                                        "evaluate",
                                        code,
                                        message.clone(),
                                    )
                                    .err()
                            };
                            let terminal_message = effect_error.map_or_else(
                                || message.clone(),
                                |accounting| {
                                    format!("{message}; effect accounting failed: {accounting}")
                                },
                            );
                            let receipt = eval_handle
                                .finish_attempt_failure(
                                    attempt,
                                    phase,
                                    code,
                                    terminal_message,
                                )
                                .ok()
                                .or_else(|| {
                                    latest_receipt
                                        .lock()
                                        .ok()
                                        .and_then(|latest| latest.clone())
                                });
                            vibelang_http::EvalResult {
                                success: false,
                                result: None,
                                error: Some(message),
                                receipt,
                            }
                        }
                    }
                };
                let _ = response_tx.send(result);
            }
        });
    }

    // Spawn runtime task
    // It outlives the shutdown signal (aborted at the end) so that the final
    // Transport Stop is still processed and sent to MIDI devices.
    let runtime_task = tokio::spawn(async move {
        loop {
            runtime.tick().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });

    // Join the Ableton Link session before the first script load so the
    // script's own `link(...)` (or silence) diffs against an already-Linked
    // runtime instead of racing it.
    if link || link_quantum.is_some() {
        if let Some(q) = link_quantum {
            if !(q.is_finite() && q > 0.0) {
                anyhow::bail!("--link-quantum must be a positive number of beats, got {q}");
            }
        }
        handle
            .send(
                TransportMessage::SetLink {
                    enabled: link,
                    quantum: link_quantum,
                }
                .into(),
            )
            .await
            .context("Failed to enable Ableton Link")?;
        if link {
            info!("Ableton Link requested via --link");
        }
    }

    // Execute initial script
    info!("Loading script: {}", file.display());
    let mut initial_pending = begin_cli_reload(&handle, &file, CliMode::Startup)?;
    if !initial_pending.attempt.is_active() {
        let receipt = initial_pending.attempt.receipt().clone();
        let terminal = initial_pending
            .into_tracked(&handle, receipt)
            .wait_terminal()
            .await?;
        require_applied(terminal)?;
        anyhow::bail!("startup candidate completed before script evaluation");
    }
    let mut stdlib_warnings = vibelang_rhai::StdlibWarningSession::default();
    let output = match stdlib_warnings.evaluate(|| {
        execute_script(
            &handle,
            &file,
            &include_paths,
            &ext_config,
            &mut initial_pending,
            &buffer_ids,
        )
    }) {
        Ok(output) => output,
        Err(error) => {
            let terminal =
                finish_cli_evaluation_failure(&handle, initial_pending, CliMode::Startup, &error)?
                    .wait_terminal()
                    .await?;
            require_applied(terminal)?;
            anyhow::bail!("startup script failed without a terminal receipt: {error}");
        }
    };
    if let Err(error) = if matches!(&output.state, ReloadMessage::ApplyCandidate { .. }) {
        Ok(())
    } else {
        record_cli_evaluation_effect(&mut initial_pending, CliMode::Startup)
    } {
        let terminal = finish_cli_attempt_failure(
            &handle,
            initial_pending,
            FailurePhase::Evaluate,
            "evaluation_effect_accounting_failed",
            format!("failed to account for startup evaluation effects: {error}"),
        )?
        .wait_terminal()
        .await?;
        require_applied(terminal)?;
        anyhow::bail!("startup evaluation effect accounting failed without terminal truth");
    }

    // Wait for all synthdefs queued during script execution to be loaded
    // This ensures modulators and voices can find their synthdefs
    info!("Waiting for synthdefs to be loaded...");
    if let Err(error) = handle.sync_and_wait().await {
        let code = cli_sync_failure(&error);
        let terminal = finish_cli_attempt_failure(
            &handle,
            initial_pending,
            FailurePhase::BackendBarrier,
            code,
            format!("backend synchronization failed before candidate submission: {error}"),
        )?
        .wait_terminal()
        .await?;
        require_applied(terminal)?;
        anyhow::bail!("startup synchronization failed without a terminal receipt: {error}");
    }
    info!("Synthdefs loaded, applying state...");

    // Only legacy script evaluation supports an early exit.
    if let Some(exit_code) = output.exit_code {
        info!("Script requested exit with code {}", exit_code);
        let terminal = submit_cli_reload_attempt(&handle, initial_pending, output.state)
            .await?
            .wait_terminal()
            .await?;
        require_applied(terminal)?;
        // Stop the running flag so the runtime task exits
        running.store(false, Ordering::SeqCst);
        // Process exit skips Drop, so release the managed child explicitly.
        drop(process);
        std::process::exit(exit_code);
    }

    // Push the initial AST + callback map to the dispatcher before applying
    // state, so the first MIDI event after reconciliation finds the right FnPtr.
    #[cfg(feature = "midi")]
    {
        let _ = midi_dispatch_tx
            .send(midi_dispatcher::DispatchState {
                ast: output.ast,
                callbacks: output.midi_callbacks,
            })
            .await;
    }

    let initial_terminal = submit_cli_reload_attempt(&handle, initial_pending, output.state)
        .await?
        .wait_terminal()
        .await?;
    require_applied(initial_terminal)?;

    // Wait for state to be fully applied before starting transport
    // This ensures MIDI devices are registered before transport starts,
    // so they receive the Start message
    handle.sync_and_wait().await.context(
        "backend synchronization failed after the reload receipt; Transport Start withheld",
    )?;
    if !graph_is_whole(&integrity_backend, "Initial load").await {
        anyhow::bail!("Initial load graph could not be confirmed");
    }
    info!("State applied");

    if midi_latency == vibelang_core::MidiLatencySetting::Auto && wait_outputs > 0.0 {
        wait_for_outputs(wait_outputs, &running).await;
    }

    if process.is_some() && !running.load(Ordering::SeqCst) {
        runtime_task.abort();
        return Ok(());
    }

    // Start transport
    let start_terminal =
        submit_cli_command(&handle, &file, Message::Transport(TransportMessage::Start))
            .await?
            .wait_terminal()
            .await?;
    require_applied(start_terminal)?;
    info!("Transport started");

    // Watch for changes if requested
    // Keep watcher alive until end of function, otherwise it gets dropped and stops watching
    let _watcher: Option<RecommendedWatcher> = if watch {
        let (tx, mut rx) = mpsc::channel::<PathBuf>(16);
        let file_clone = file.clone();
        let include_paths_clone = include_paths.clone();
        let ext_config_clone = ext_config.clone();
        let reload_buffer_ids = buffer_ids.clone();
        let handle_clone = handle.clone();
        let reload_backend = integrity_backend.clone();
        #[cfg(feature = "midi")]
        let midi_dispatch_tx_clone = midi_dispatch_tx.clone();

        // Setup file watcher
        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<notify::Event>| {
                if let Ok(event) = res {
                    if event.kind.is_modify() || event.kind.is_create() {
                        for path in event.paths {
                            // Only reload for vibe script files. Editor swap
                            // files, git objects, and WAVs written by record(...)
                            // land in the watched tree and must not trigger a
                            // full ~600ms eval+reconcile.
                            if path
                                .extension()
                                .and_then(|ext| ext.to_str())
                                .map(|ext| ext.eq_ignore_ascii_case("vibe"))
                                .unwrap_or(false)
                            {
                                let _ = tx.blocking_send(path);
                            }
                        }
                    }
                }
            },
            Config::default().with_poll_interval(Duration::from_millis(500)),
        )?;

        // Watch the script file and its directory
        watcher.watch(file.parent().unwrap_or(&file), RecursiveMode::Recursive)?;
        info!("Watching for changes...");

        // Handle file change events
        let watch_running = running.clone();
        tokio::spawn(async move {
            while watch_running.load(Ordering::SeqCst) {
                if let Some(_path) = rx.recv().await {
                    // Debounce - wait a bit for multiple changes to settle
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    // Drain any pending events
                    while rx.try_recv().is_ok() {}

                    info!("File changed, reloading...");
                    let mut pending =
                        match begin_cli_reload(&handle_clone, &file_clone, CliMode::Watch) {
                            Ok(pending) => pending,
                            Err(error) => {
                                let outcome = Err(error);
                                error!(
                                    "Failed to allocate watch attempt: {}",
                                    watch_outcome_report(&outcome)
                                );
                                if watch_should_continue(&outcome) {
                                    continue;
                                }
                                break;
                            }
                        };
                    let tracked = if !pending.attempt.is_active() {
                        let receipt = pending.attempt.receipt().clone();
                        Ok(pending.into_tracked(&handle_clone, receipt))
                    } else {
                        // Evaluation is synchronous and can take seconds (a URL
                        // sample downloading, a script calling exec). Run on
                        // a plain worker, the runtime task can sit behind it in
                        // this worker's queue and the music stops until it
                        // returns; block_in_place hands the queue to another
                        // thread first.
                        match tokio::task::block_in_place(|| {
                            stdlib_warnings.evaluate(|| {
                                execute_script(
                                    &handle_clone,
                                    &file_clone,
                                    &include_paths_clone,
                                    &ext_config_clone,
                                    &mut pending,
                                    &reload_buffer_ids,
                                )
                            })
                        }) {
                            Ok(output) => {
                                if let Err(error) =
                                    if matches!(&output.state, ReloadMessage::ApplyCandidate { .. })
                                    {
                                        Ok(())
                                    } else {
                                        record_cli_evaluation_effect(&mut pending, CliMode::Watch)
                                    }
                                {
                                    finish_cli_attempt_failure(
                                        &handle_clone,
                                        pending,
                                        FailurePhase::Evaluate,
                                        "evaluation_effect_accounting_failed",
                                        format!(
                                            "failed to account for watch evaluation effects: {error}"
                                        ),
                                    )
                                } else {
                                    #[cfg(feature = "midi")]
                                    {
                                        let _ = midi_dispatch_tx_clone
                                            .send(midi_dispatcher::DispatchState {
                                                ast: output.ast,
                                                callbacks: output.midi_callbacks,
                                            })
                                            .await;
                                    }
                                    submit_cli_reload_attempt(&handle_clone, pending, output.state)
                                        .await
                                }
                            }
                            Err(error) => finish_cli_evaluation_failure(
                                &handle_clone,
                                pending,
                                CliMode::Watch,
                                &error,
                            ),
                        }
                    };
                    // Errors are recovered and the music keeps playing: every
                    // outcome is logged, and the watcher only stops when the
                    // runtime itself is gone (see `watch_should_continue`).
                    let outcome = match tracked {
                        Ok(tracked) => tracked.wait_terminal().await,
                        Err(error) => Err(error),
                    };
                    let report = watch_outcome_report(&outcome);
                    if matches!(
                        &outcome,
                        Ok(MutationReceipt {
                            state: ReceiptState::Terminal(TerminalOutcome::Applied(_)),
                            ..
                        })
                    ) {
                        info!("{report}");
                    } else {
                        error!("{report}");
                    }
                    if !watch_should_continue(&outcome) {
                        break;
                    }
                }
            }
        });

        Some(watcher)
    } else {
        None
    };

    // Wait for shutdown
    while running.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Stop transport
    let stop_terminal =
        submit_cli_command(&handle, &file, Message::Transport(TransportMessage::Stop))
            .await?
            .wait_terminal()
            .await?;
    require_applied(stop_terminal)?;
    info!("Transport stopped");
    // The MIDI Stop leaves through the output latency delay line.
    tokio::time::sleep(
        vibelang_core::MidiLatencyCompensation::global().compensation()
            + Duration::from_millis(100),
    )
    .await;

    // Wait for runtime task
    runtime_task.abort();

    info!("Goodbye!");
    Ok(())
}

/// Wait until the measured output latency is there (the outputs are wired to
/// hardware) and has not changed for a while, at most `secs` seconds.
async fn wait_for_outputs(secs: f64, running: &AtomicBool) {
    let started = std::time::Instant::now();
    let mut gate = OutputGate::default();
    while running.load(Ordering::SeqCst) {
        let waited = started.elapsed();
        let latency = vibelang_core::MidiLatencyCompensation::global().measured();
        if gate.settled(latency, waited) {
            info!(
                "Outputs wired after {:.1} s, output latency {:.2} ms",
                waited.as_secs_f64(),
                latency.as_secs_f64() * 1e3
            );
            return;
        }
        if waited.as_secs_f64() >= secs {
            warn!("Outputs not wired or not settled after {secs} s; starting anyway");
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Decides when the measured output latency counts as settled.
#[derive(Default)]
struct OutputGate {
    latency: Duration,
    since: Duration,
}

impl OutputGate {
    const SETTLE: Duration = Duration::from_millis(1500);

    fn settled(&mut self, latency: Duration, now: Duration) -> bool {
        if latency != self.latency {
            self.latency = latency;
            self.since = now;
        }
        !latency.is_zero() && now.saturating_sub(self.since) >= Self::SETTLE
    }
}

#[cfg(test)]
mod output_gate_tests {
    use super::*;

    #[test]
    fn waits_for_a_latency_that_stays_unchanged() {
        let ms = Duration::from_millis;
        let mut gate = OutputGate::default();
        assert!(!gate.settled(Duration::ZERO, ms(0)));
        assert!(!gate.settled(Duration::ZERO, ms(5000)), "nothing wired yet");
        assert!(!gate.settled(ms(20), ms(5100)));
        assert!(
            !gate.settled(ms(39), ms(6500)),
            "changed while more links appear"
        );
        assert!(!gate.settled(ms(39), ms(7999)));
        assert!(gate.settled(ms(39), ms(8000)));
    }
}

/// Whether the graph the server just built is whole — every synth the script
/// asked for present, and every one of them actually connected to the output.
/// A loud report naming what went missing when it is not.
///
/// Two ways a reload leaves a graph that looks fine and is not:
///
/// 1. A voice instantiated against a SynthDef the server does not have. Some
///    voices play, others are silent, nothing looks broken from the outside.
/// 2. Every synth present and correct, but one of them writing an audio bus
///    that nothing downstream reads any more — a node placed on the wrong
///    side of the node that consumes its bus. scsynth zeroes audio buses
///    every block, so that whole branch of the instrument goes silent with
///    a full, healthy-looking node tree. Nothing is refused, so (1) sees it
///    as a clean reload.
///
/// Call it after a `/sync` barrier, so the server has already answered for
/// every `/s_new` and its tree is the one this reload built.
async fn graph_is_whole(backend: &Arc<vibelang_core::ScsynthBackend>, what: &str) -> bool {
    let missing = backend.take_missing_synthdefs();
    if !missing.is_empty() {
        let mut names: Vec<&str> = missing.iter().map(|m| m.def.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        error!(
            "{} FAILED: the graph is incomplete — scsynth has no SynthDef for {} \
             of the synths it was asked to create ({}). Those voices are SILENT. \
             Check the server's own log for `exception in GraphDef_Recv` (a UGen \
             it does not have), then fix the script and reload.",
            what,
            missing.len(),
            names.join(", ")
        );
        return false;
    }

    // A failed query cannot confirm graph integrity.
    checked_audio_paths(backend.audio_path_breaks().await, what)
}

fn checked_audio_paths<T: std::fmt::Display, E: std::fmt::Display>(
    result: std::result::Result<Vec<T>, E>,
    what: &str,
) -> bool {
    let breaks = match result {
        Ok(breaks) => breaks,
        Err(e) => {
            error!(
                "{} could not be confirmed: could not read the server's node tree ({})",
                what, e
            );
            return false;
        }
    };
    if breaks.is_empty() {
        return true;
    }

    error!(
        "{} FAILED: the graph is whole but not connected — {} node(s) write an \
         audio bus nothing downstream reads, so everything feeding them is \
         SILENT even though every SynthDef loaded and every synth is alive.",
        what,
        breaks.len()
    );
    for audio_break in &breaks {
        error!("  {}", audio_break);
    }
    false
}

/// Run in TUI mode
#[allow(clippy::too_many_arguments)]
/// Extension configuration for scripts.
/// This is a simple struct that mirrors vibelang_rhai::ExtensionConfig
/// but is always available regardless of feature flags.
#[derive(Debug, Clone, Default)]
struct ExtensionSettings {
    pub filesystem: bool,
    pub exec: bool,
    pub networking: bool,
    pub fs_base_path: Option<String>,
}

/// Build extension configuration from CLI flags.
fn build_extension_config(
    no_extensions: bool,
    no_fs: bool,
    no_exec: bool,
    no_net: bool,
    fs_sandbox: Option<String>,
) -> ExtensionSettings {
    if no_extensions {
        // All extensions disabled
        ExtensionSettings::default()
    } else {
        ExtensionSettings {
            filesystem: !no_fs,
            exec: !no_exec,
            networking: !no_net,
            fs_base_path: fs_sandbox,
        }
    }
}

/// Output of a script execution — always includes the resolved [`ScriptState`];
/// when `midi` is on, also includes the compiled AST and any `FnPtr` callbacks
/// the script registered via `mpk.on_note(...)` / `on_cc(...)` / etc., so the
/// CLI can hand them off to `midi_dispatcher` for live event delivery.
struct ScriptOutput {
    state: ReloadMessage,
    exit_code: Option<i32>,
    #[cfg(feature = "midi")]
    ast: rhai::AST,
    #[cfg(feature = "midi")]
    midi_callbacks: std::collections::HashMap<u64, rhai::FnPtr>,
}

fn execute_script(
    handle: &vibelang_core::RuntimeHandle,
    file: &PathBuf,
    include_paths: &[PathBuf],
    ext_settings: &ExtensionSettings,
    pending: &mut PendingCliMutation,
    buffer_ids: &vibelang_core::traits::BufferAllocator,
) -> std::result::Result<ScriptOutput, RhaiError> {
    let source = std::fs::read_to_string(file)?;
    let versioned = vibelang_rhai::select_language(&source)? == vibelang_rhai::LanguageVersion::V2;
    pending.versioned_source = versioned;
    let mut engine = if versioned {
        ScriptEngine::for_runtime(handle)?
    } else {
        ScriptEngine::new()
    };

    // Register extensions if enabled
    #[cfg(any(feature = "ext-fs", feature = "ext-exec", feature = "ext-net"))]
    {
        let mut config = vibelang_rhai::ExtensionConfig::new();
        if ext_settings.filesystem {
            config.filesystem = true;
        }
        if ext_settings.exec {
            config.exec = true;
        }
        if ext_settings.networking {
            config.networking = true;
        }
        if let Some(ref base_path) = ext_settings.fs_base_path {
            config.fs_base_path = Some(base_path.clone());
        }
        if !versioned {
            engine.register_extensions(&config);
        }
    }
    #[cfg(not(any(feature = "ext-fs", feature = "ext-exec", feature = "ext-net")))]
    {
        let _ = ext_settings; // Suppress unused warning
    }

    // Add import paths
    engine.set_buffer_allocator(buffer_ids.clone());
    for path in include_paths {
        engine.add_import_path(path.clone());
    }

    // Add stdlib path (auto-extracts if needed)
    let stdlib_path = PathBuf::from(vibelang_std::stdlib_path());
    engine.add_import_path(stdlib_path.clone());
    // Also add parent so "stdlib/..." imports work
    if let Some(parent) = stdlib_path.parent() {
        engine.add_import_path(parent.to_path_buf());
    }

    // Use execute_file which sets up the module resolver properly.
    // With `midi`, also capture the compiled AST + registered FnPtr callbacks
    // so the CLI's `midi_dispatcher` can call them when MIDI events arrive.
    if versioned {
        let vibelang_rhai::ScriptEvaluation::V2(candidate) =
            engine.evaluate_file_source(file, &source)?
        else {
            unreachable!("explicit language selected")
        };
        return Ok(ScriptOutput {
            state: ReloadMessage::ApplyCandidate { candidate },
            exit_code: None,
            #[cfg(feature = "midi")]
            ast: rhai::AST::empty(),
            #[cfg(feature = "midi")]
            midi_callbacks: Default::default(),
        });
    }
    #[cfg(feature = "midi")]
    {
        let (state, ast, midi_callbacks) = engine.execute_file_full(file)?;
        Ok(ScriptOutput {
            state: state.into(),
            exit_code: vibelang_rhai::get_exit_code(),
            ast,
            midi_callbacks,
        })
    }
    #[cfg(not(feature = "midi"))]
    {
        let state = engine.execute_file(file)?;
        Ok(ScriptOutput {
            state: state.into(),
            exit_code: vibelang_rhai::get_exit_code(),
        })
    }
}

/// Evaluate a code string dynamically (for /eval endpoint).
#[cfg(feature = "api")]
fn evaluate_code(
    code: &str,
    include_paths: &[PathBuf],
    ext_settings: &ExtensionSettings,
    buffer_ids: &vibelang_core::traits::BufferAllocator,
) -> std::result::Result<vibelang_core::reload::ScriptState, RhaiError> {
    let mut engine = ScriptEngine::new();
    engine.set_buffer_allocator(buffer_ids.clone());

    // Register extensions if enabled
    #[cfg(any(feature = "ext-fs", feature = "ext-exec", feature = "ext-net"))]
    {
        let mut config = vibelang_rhai::ExtensionConfig::new();
        if ext_settings.filesystem {
            config.filesystem = true;
        }
        if ext_settings.exec {
            config.exec = true;
        }
        if ext_settings.networking {
            config.networking = true;
        }
        if let Some(ref base_path) = ext_settings.fs_base_path {
            config.fs_base_path = Some(base_path.clone());
        }
        engine.register_extensions(&config);
    }
    #[cfg(not(any(feature = "ext-fs", feature = "ext-exec", feature = "ext-net")))]
    {
        let _ = ext_settings;
    }

    // Add import paths
    for path in include_paths {
        engine.add_import_path(path.clone());
    }

    // Add stdlib path (auto-extracts if needed)
    let stdlib_path = PathBuf::from(vibelang_std::stdlib_path());
    engine.add_import_path(stdlib_path.clone());
    if let Some(parent) = stdlib_path.parent() {
        engine.add_import_path(parent.to_path_buf());
    }

    // Execute the code string
    let state = engine.execute(code)?;

    Ok(state)
}

/// Build a Rhai engine for dispatching MIDI callbacks.
///
/// The dispatcher engine is separate from the per-execution `ScriptEngine` so
/// it can outlive script reloads and be shared across the dispatcher task.
/// It registers the same VibeLang API + DSP API used during script execution
/// so user callbacks (e.g. `print(n)`) resolve normally.
#[cfg(feature = "midi")]
fn make_dispatcher_engine() -> rhai::Engine {
    let mut engine = rhai::Engine::new();
    engine.set_max_expr_depths(4096, 4096);
    engine.set_max_call_levels(4096);
    engine.on_print(|text| log::info!("[script] {}", text));
    engine.on_debug(|text, source, pos| {
        let loc = match (source, pos) {
            (Some(src), pos) if !pos.is_none() => format!(" ({}:{})", src, pos),
            (Some(src), _) => format!(" ({})", src),
            (None, pos) if !pos.is_none() => format!(" ({})", pos),
            _ => String::new(),
        };
        log::debug!("[script]{} {}", loc, text);
    });
    vibelang_rhai::api::register_api(&mut engine);
    vibelang_dsp::register_dsp_api(&mut engine);
    engine
}

/// Extract the synthdef name from SuperCollider synthdef bytes.
fn extract_synthdef_name(bytes: &[u8]) -> Option<String> {
    // Minimum size: 4 (magic) + 4 (version) + 2 (count) + 1 (name length) + 1 (at least one char)
    if bytes.len() < 12 {
        return None;
    }

    // Check magic "SCgf"
    if &bytes[0..4] != b"SCgf" {
        return None;
    }

    // Skip version (4 bytes) and count (2 bytes)
    // Name starts at offset 10
    let name_len = bytes[10] as usize;
    if bytes.len() < 11 + name_len {
        return None;
    }

    String::from_utf8(bytes[11..11 + name_len].to_vec()).ok()
}

#[cfg(feature = "midi")]
fn list_midi_devices() {
    use midir::{MidiInput, MidiOutput};

    println!("MIDI Input Devices:");
    println!("-------------------");
    if let Ok(midi_in) = MidiInput::new("vibelang-cli2") {
        for (i, port) in midi_in.ports().iter().enumerate() {
            if let Ok(name) = midi_in.port_name(port) {
                println!("  {}: {}", i, name);
            }
        }
    }

    println!();
    println!("PipeWire MIDI 2.0 / UMP Input Devices:");
    println!("--------------------------------------");
    for dev in vibelang_core::midi::list_pipewire_midi2_inputs() {
        println!("  {}: {}", dev.id.raw(), dev.name);
    }

    println!();
    println!("MIDI Output Devices:");
    println!("--------------------");
    if let Ok(midi_out) = MidiOutput::new("vibelang-cli2") {
        for (i, port) in midi_out.ports().iter().enumerate() {
            if let Ok(name) = midi_out.port_name(port) {
                println!("  {}: {}", i, name);
            }
        }
    }
}

#[cfg(test)]
mod reload_reporting_tests {
    use super::checked_audio_paths;

    #[test]
    fn failed_graph_query_cannot_confirm_reload() {
        assert!(!checked_audio_paths(
            Err::<Vec<&str>, _>("node tree timeout"),
            "Reload"
        ));
    }

    #[test]
    fn confirmed_graph_requires_no_audio_path_breaks() {
        assert!(checked_audio_paths(
            Ok::<_, &str>(Vec::<&str>::new()),
            "Reload"
        ));
        assert!(!checked_audio_paths(
            Ok::<_, &str>(vec!["disconnected voice"]),
            "Reload"
        ));
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use async_trait::async_trait;
    use std::path::Path;
    use vibelang_core::compat::Instant;
    use vibelang_core::mutation::{
        ComponentOutcome, ComponentState, Diagnostic, DiagnosticSeverity, EventSequence,
        FailurePhase, Partial, ReceiptTimestamps, Rejected, RequestIdentity, RevisionId,
        RollbackState, RuntimeEpoch, Superseded, Timestamp, MUTATION_SCHEMA_VERSION,
    };
    use vibelang_core::{AddAction, Backend, BufferId, BufferInfo, NodeId, ParamMap};

    #[derive(Debug)]
    struct CarrierBackendError;

    impl std::fmt::Display for CarrierBackendError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("carrier backend error")
        }
    }

    impl std::error::Error for CarrierBackendError {}

    struct CarrierBackend;

    #[async_trait]
    impl Backend for CarrierBackend {
        type Error = CarrierBackendError;

        async fn load_synthdef(
            &self,
            _name: &str,
            _data: &[u8],
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn create_synth(
            &self,
            _def: &str,
            _node: NodeId,
            _target: NodeId,
            _action: AddAction,
            _params: &ParamMap,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn create_group(
            &self,
            _node: NodeId,
            _target: NodeId,
            _action: AddAction,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn free_node(&self, _node: NodeId) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn run_node(
            &self,
            _node: NodeId,
            _running: bool,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn set_param(
            &self,
            _node: NodeId,
            _param: &str,
            _value: f32,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn map_param_to_bus(
            &self,
            _node: NodeId,
            _param: &str,
            _bus: u32,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn load_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames: 0,
                channels: 1,
                sample_rate: 44_100.0,
            })
        }

        async fn alloc_buffer(
            &self,
            _id: BufferId,
            frames: u32,
            channels: u16,
        ) -> std::result::Result<BufferInfo, Self::Error> {
            Ok(BufferInfo {
                frames,
                channels,
                sample_rate: 44_100.0,
            })
        }

        async fn write_buffer(
            &self,
            _id: BufferId,
            _path: &Path,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        async fn free_buffer(&self, _id: BufferId) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn current_time(&self) -> Instant {
            Instant::now()
        }
    }

    fn receipt(state: ReceiptState) -> MutationReceipt {
        let now = Timestamp::parse("2026-07-17T08:00:00Z").unwrap();
        MutationReceipt {
            schema_version: MUTATION_SCHEMA_VERSION,
            attempt_id: vibelang_core::mutation::AttemptId::new(),
            runtime_epoch: RuntimeEpoch::new(),
            revision: Some(RevisionId::new(7).unwrap()),
            event_sequence: EventSequence::new(11).unwrap(),
            request: RequestIdentity {
                kind: MutationKind::Candidate {
                    origin: CandidateOrigin::WatchReload,
                },
                source: MutationSource::Cli {
                    mode: CliMode::Watch,
                    source: Some("song.vibe".into()),
                },
                submission_digest: None,
                operation_digest: None,
                idempotency_key_present: false,
                expected_revision: None,
                atomicity: Atomicity::BestEffort,
                supersession: SupersessionPolicy::ReplacePending {
                    key: "song.vibe".into(),
                },
            },
            state,
            previous_confirmed_revision: Some(RevisionId::new(6).unwrap()),
            timestamps: ReceiptTimestamps {
                submitted_at: now.clone(),
                accepted_at: Some(now.clone()),
                last_transition_at: now,
                terminal_at: None,
            },
            diagnostics: Vec::new(),
        }
    }

    #[tokio::test]
    async fn cli_success_preserves_preallocated_attempt_through_admission() {
        let runtime = Runtime::new(CarrierBackend);
        let handle = runtime.handle();
        let pending = begin_cli_reload(&handle, Path::new("song.vibe"), CliMode::Startup).unwrap();
        let attempt_id = pending.attempt.receipt().attempt_id;

        let tracked = submit_cli_reload_attempt(
            &handle,
            pending,
            vibelang_core::reload::ScriptState::default(),
        )
        .await
        .unwrap();

        assert_eq!(tracked.initial_receipt.attempt_id, attempt_id);
        assert!(matches!(
            tracked.initial_receipt.state,
            ReceiptState::Accepted { .. }
        ));
        assert!(tracked.initial_receipt.revision.is_some());
    }

    #[test]
    fn unchanged_watch_reload_does_not_repeat_stdlib_deprecations() {
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl Write for Log {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().write(data)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        vibelang_dsp::set_deploy_callback(|_| Ok(()));
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("watch.vibe");
        let legacy = r#"
            import "stdlib/bass/acid/acid_303_classic.vibe";
            import "stdlib/effects/filters/moog_filter.vibe";
            voice("bass").on("acid_303_classic");
            fx("filter").synth("moog_filter").apply();
        "#;
        let canonical = legacy
            .replace("acid_303_classic", "acid_classic")
            .replace("moog_filter", "ladder_lowpass_24");
        let mut warnings = vibelang_rhai::StdlibWarningSession::default();
        for (mode, source, expected) in [
            (CliMode::Startup, legacy, 4),
            (CliMode::Watch, legacy, 4),
            (CliMode::Watch, canonical.as_str(), 4),
            (CliMode::Watch, legacy, 8),
        ] {
            let runtime = Runtime::new(CarrierBackend);
            let handle = runtime.handle();
            std::fs::write(&file, source).unwrap();
            let mut pending = begin_cli_reload(&handle, &file, mode).unwrap();
            warnings
                .evaluate(|| {
                    execute_script(
                        &handle,
                        &file,
                        &[],
                        &ExtensionSettings::default(),
                        &mut pending,
                        &vibelang_core::traits::BufferAllocator::default(),
                    )
                })
                .unwrap();
            let entries = log.0.lock().unwrap();
            let entries = std::str::from_utf8(&entries).unwrap();
            assert_eq!(
                entries.matches("Deprecated stdlib").count(),
                expected,
                "{entries}"
            );
        }
    }

    #[tokio::test]
    async fn reload_ack_cli_file_watch_uses_runtime_config_and_keeps_v1_default() {
        let mut runtime = Runtime::new(CarrierBackend);
        let handle = runtime.handle();
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("reload.vibe");
        let settings = ExtensionSettings::default();
        let mut last_revision = None;
        for (mode, gain) in [(CliMode::Startup, 1.0), (CliMode::Watch, 0.25)] {
            std::fs::write(
                &file,
                format!("// vibe-api: 2\nvoice(\"v\").synth(\"sine\").gain({gain:.2}).apply();"),
            )
            .unwrap();
            let mut pending = begin_cli_reload(&handle, &file, mode).unwrap();
            let output = execute_script(
                &handle,
                &file,
                &[],
                &settings,
                &mut pending,
                &vibelang_core::traits::BufferAllocator::default(),
            )
            .unwrap();
            assert!(matches!(
                &output.state,
                ReloadMessage::ApplyCandidate { .. }
            ));
            assert_eq!(output.exit_code, None);
            let tracked = submit_cli_reload_attempt(&handle, pending, output.state)
                .await
                .unwrap();
            let attempt_id = tracked.initial_receipt.attempt_id;
            let accepted = handle.source_reload_snapshot().accepted.unwrap();
            let projection =
                source_reload_projection(&handle, tracked.initial_receipt.attempt_id).unwrap();
            assert!(projection.contains(&format!("generation={} ", accepted.generation)));
            assert!(projection.contains("state=accepted"));
            assert!(projection.contains(&format!("accepted_generation={}", accepted.generation)));
            assert!(projection.contains("applied_generation=none"));
            assert!(projection.contains("currently_audible_generation=none"));
            assert!(projection.contains("next_action=wait for the terminal receipt"));
            assert!(Some(accepted.revision) > last_revision);
            last_revision = Some(accepted.revision);
            let vibelang_core::candidate::DeclarationPayload::Authoring {
                declaration: vibelang_core::candidate::AuthoringDeclaration::Voice(voice),
                ..
            } = accepted.candidate.declarations()[0].payload()
            else {
                panic!("voice configuration required")
            };
            assert_eq!(voice.gain.get(), gain);
            runtime.tick().await;
            let terminal = tracked.wait_terminal().await.unwrap();
            assert!(matches!(
                terminal.state,
                ReceiptState::Terminal(TerminalOutcome::Rejected(_))
            ));
            assert!(require_applied(terminal).is_err());
            assert!(handle.source_reload_snapshot().applied.is_none());
            let projection = source_reload_projection(&handle, attempt_id).unwrap();
            assert!(projection.contains("state=rejected"));
            assert!(projection.contains("applied_generation=none"));
        }
        let mut engine = ScriptEngine::for_runtime(&handle).unwrap();
        std::fs::write(&file, "set_tempo(117.0);").unwrap();
        assert!(matches!(
            engine
                .evaluate_file_source(
                    &file,
                    "// vibe-api: 2\nvoice(\"snapshot\").synth(\"sine\").apply();"
                )
                .unwrap(),
            vibelang_rhai::ScriptEvaluation::V2(_)
        ));
        let mut pending = begin_cli_reload(&handle, &file, CliMode::Startup).unwrap();
        let output = execute_script(
            &handle,
            &file,
            &[],
            &settings,
            &mut pending,
            &vibelang_core::traits::BufferAllocator::default(),
        )
        .unwrap();
        assert!(matches!(output.state, ReloadMessage::Apply { .. }));
        std::fs::write(&file, "// vibe-api: 2\nmissing_function();").unwrap();
        let mut pending = begin_cli_reload(&handle, &file, CliMode::Watch).unwrap();
        let error = match execute_script(
            &handle,
            &file,
            &[],
            &settings,
            &mut pending,
            &vibelang_core::traits::BufferAllocator::default(),
        ) {
            Err(e) => e,
            Ok(_) => panic!("invalid source must reject"),
        };
        std::fs::write(&file, "unversioned source replaced the failed evaluation").unwrap();
        let tracked =
            finish_cli_evaluation_failure(&handle, pending, CliMode::Watch, &error).unwrap();
        let projection = receipt_projection(&tracked.initial_receipt).join("\n");
        assert!(projection.contains("phase=Evaluate"), "{projection}");
        assert!(
            projection.contains(&format!("source={}", file.display())),
            "{projection}"
        );
        assert!(projection.contains("line=2"), "{projection}");
        let observation =
            source_reload_projection(&handle, tracked.initial_receipt.attempt_id).unwrap();
        assert!(observation.contains("state=rejected"));
        assert!(observation.contains("next_action=correct the failed phase/source"));
        assert!(matches!(
            tracked.initial_receipt.state,
            ReceiptState::Terminal(TerminalOutcome::Rejected(_))
        ));
        assert!(!handle.source_reload_snapshot().fenced);
        assert_eq!(
            handle.source_reload_snapshot().accepted.unwrap().revision,
            last_revision.unwrap()
        );
    }

    #[test]
    fn cli_parse_failure_is_effect_free_rejected_attempt() {
        let runtime = Runtime::new(CarrierBackend);
        let handle = runtime.handle();
        let pending = begin_cli_reload(&handle, Path::new("song.vibe"), CliMode::Startup).unwrap();
        let attempt_id = pending.attempt.receipt().attempt_id;

        let tracked = finish_cli_evaluation_failure(
            &handle,
            pending,
            CliMode::Startup,
            &RhaiError::Parse("unexpected token".into()),
        )
        .unwrap();

        assert_eq!(tracked.initial_receipt.attempt_id, attempt_id);
        assert!(tracked.initial_receipt.revision.is_none());
        let ReceiptState::Terminal(TerminalOutcome::Rejected(rejected)) =
            tracked.initial_receipt.state
        else {
            panic!("parse failure must be rejected");
        };
        assert_eq!(rejected.phase, FailurePhase::Parse);
        assert_eq!(rejected.code, "script_parse_failed");
    }

    #[test]
    fn cli_v2_contract_failures_are_effect_free_and_classified() {
        let language = RhaiError::Language(
            vibelang_rhai::LanguageSelectionError::V2RequiresVersionedEntryPoint,
        );
        let foundation = RhaiError::Foundation(vibelang_rhai::FoundationError::NoActiveEvaluation);

        assert!(language.definitely_no_effect());
        assert_eq!(
            cli_script_failure(&language),
            (FailurePhase::Decode, "language_contract_rejected")
        );
        assert!(foundation.definitely_no_effect());
        assert_eq!(
            cli_script_failure(&foundation),
            (FailurePhase::Validate, "candidate_validation_failed")
        );
    }

    #[test]
    fn cli_and_http_eager_failures_are_partial_on_their_canonical_attempts() {
        for (mode, expected_path) in [
            (CliMode::Watch, "cli/watch/evaluation"),
            (CliMode::EvalServer, "http/eval/evaluation"),
        ] {
            let runtime = Runtime::new(CarrierBackend);
            let handle = runtime.handle();
            let pending = begin_cli_reload(&handle, Path::new("song.vibe"), mode).unwrap();
            let attempt_id = pending.attempt.receipt().attempt_id;

            let tracked = finish_cli_evaluation_failure(
                &handle,
                pending,
                mode,
                &RhaiError::Script("extension failed after writing output".into()),
            )
            .unwrap();

            assert_eq!(tracked.initial_receipt.attempt_id, attempt_id);
            assert!(tracked.initial_receipt.revision.is_none());
            let ReceiptState::Terminal(TerminalOutcome::Partial(partial)) =
                tracked.initial_receipt.state
            else {
                panic!("eager evaluation failure must be partial");
            };
            assert!(!partial.fenced);
            assert_eq!(partial.phase, FailurePhase::Evaluate);
            assert_eq!(partial.code, "script_evaluation_failed");
            assert_eq!(partial.components[0].path, expected_path);
        }
    }

    #[test]
    fn queue_admission_is_pending_not_terminal_success() {
        let accepted = receipt(ReceiptState::Accepted {
            queue_position: Some(2),
        });
        let projection = receipt_projection(&accepted).join("\n");

        assert!(projection.starts_with("PENDING"));
        assert!(projection.contains("scope=queue_admitted"));
        assert!(projection.contains("terminal truth pending"));
        assert!(!projection.contains("APPLIED"));
        assert!(require_applied(accepted)
            .unwrap_err()
            .to_string()
            .contains("queue admission is not application"));
    }

    #[tokio::test]
    async fn terminal_wait_preserves_readiness_and_late_partial_truth() {
        let accepted = receipt(ReceiptState::Accepted {
            queue_position: Some(1),
        });
        let mut staging = accepted.clone();
        staging.event_sequence = EventSequence::new(12).unwrap();
        staging.state = ReceiptState::Staging {
            completed: 1,
            total: 2,
        };
        let mut partial = accepted.clone();
        partial.event_sequence = EventSequence::new(13).unwrap();
        partial.state = ReceiptState::Terminal(TerminalOutcome::Partial(Partial {
            phase: FailurePhase::BackendBarrier,
            code: "backend_sync_failed".into(),
            components: Vec::new(),
            rollback: RollbackState::Uncertain,
            fenced: true,
            last_confirmed_revision: Some(RevisionId::new(6).unwrap()),
        }));
        let (send, updates) = mpsc::unbounded_channel();
        send.send(accepted.clone()).unwrap();
        send.send(staging).unwrap();
        send.send(partial.clone()).unwrap();
        drop(send);

        let terminal = TrackedMutation {
            initial_receipt: accepted,
            updates,
            runtime: None,
        }
        .wait_terminal()
        .await
        .unwrap();

        assert_eq!(terminal, partial);
        assert!(require_applied(terminal).is_err());
    }

    #[test]
    fn late_partial_overrides_accepted_and_reports_recovery() {
        let mut partial = receipt(ReceiptState::Terminal(TerminalOutcome::Partial(Partial {
            phase: FailurePhase::BackendBarrier,
            code: "backend_sync_failed".into(),
            components: vec![ComponentOutcome {
                path: "reload/routes".into(),
                action: "reconcile".into(),
                state: ComponentState::Uncertain,
                effective_at: None,
                confirmation: None,
                diagnostic: None,
            }],
            rollback: RollbackState::Uncertain,
            fenced: false,
            last_confirmed_revision: Some(RevisionId::new(6).unwrap()),
        })));
        partial.diagnostics.push(Diagnostic {
            severity: DiagnosticSeverity::Error,
            code: "backend_sync_failed".into(),
            message: "scsynth rejected the barrier".into(),
            component_path: Some("reload/routes".into()),
            source_span: None,
        });
        let projection = receipt_projection(&partial).join("\n");

        assert!(projection.starts_with("PARTIAL"));
        assert!(projection.contains("component=reload/routes"));
        assert!(projection.contains("fenced=false"));
        assert!(projection.contains("the runtime keeps running"));
        assert!(!projection.contains("continue_best_effort"));
        assert!(!projection.contains("APPLIED"));
        let error = require_applied(partial).unwrap_err().to_string();
        assert!(error.contains("is Partial"));
        assert!(error.contains("reload to reconcile"));
        assert!(!error.contains("continue_best_effort"));
    }

    fn watch_partial_receipt() -> MutationReceipt {
        receipt(ReceiptState::Terminal(TerminalOutcome::Partial(Partial {
            phase: FailurePhase::BackendBarrier,
            code: "backend_sync_failed".into(),
            components: vec![
                ComponentOutcome {
                    path: "reload/groups".into(),
                    action: "create".into(),
                    state: ComponentState::Applied,
                    effective_at: None,
                    confirmation: None,
                    diagnostic: None,
                },
                ComponentOutcome {
                    path: "reload/routes".into(),
                    action: "reconcile".into(),
                    state: ComponentState::Failed,
                    effective_at: None,
                    confirmation: None,
                    diagnostic: None,
                },
            ],
            rollback: RollbackState::Uncertain,
            fenced: false,
            last_confirmed_revision: Some(RevisionId::new(6).unwrap()),
        })))
    }

    #[test]
    fn watch_keeps_watching_after_partial_and_names_failed_components() {
        let outcome = Ok(watch_partial_receipt());

        assert!(watch_should_continue(&outcome));
        let report = watch_outcome_report(&outcome);
        assert!(report.contains(&outcome.as_ref().unwrap().attempt_id.to_string()));
        assert!(report.contains("is Partial [backend_sync_failed]"));
        assert!(report.contains("reload/routes (reconcile Failed)"));
        assert!(!report.contains("reload/groups"));
        assert!(report.contains("continuing to watch"));
        assert!(!report.contains("stopped"));
        assert!(!report.contains("fenced"));
        assert!(!report.contains("acknowledge"));
    }

    #[test]
    fn watch_keeps_watching_after_every_terminal_receipt() {
        let rejected = receipt(ReceiptState::Terminal(TerminalOutcome::Rejected(
            Rejected {
                phase: FailurePhase::Parse,
                code: "script_parse_failed".into(),
                message: "unexpected token".into(),
                rollback: RollbackState::NotNeeded,
                preserved_revision: Some(RevisionId::new(6).unwrap()),
            },
        )));
        let outcome = Ok(rejected);
        assert!(watch_should_continue(&outcome));
        assert!(watch_outcome_report(&outcome).contains("continuing to watch"));

        let pending = Ok(receipt(ReceiptState::Accepted {
            queue_position: Some(1),
        }));
        assert!(watch_should_continue(&pending));
    }

    #[test]
    fn watch_stops_only_when_the_runtime_is_gone() {
        let recoverable: Vec<anyhow::Error> = vec![
            anyhow::anyhow!("timed out waiting for terminal receipt: attempt 1 remains pending"),
            anyhow::anyhow!("receipt stream closed while attempt 1 remained pending"),
            vibelang_core::Error::ChannelFull.into(),
            vibelang_core::Error::SyncTimeout.into(),
            vibelang_core::Error::AcknowledgementLost.into(),
        ];
        for error in recoverable {
            let outcome: Result<MutationReceipt> = Err(error);
            assert!(watch_should_continue(&outcome), "{outcome:?}");
            let report = watch_outcome_report(&outcome);
            assert!(report.contains("continuing to watch"), "{report}");
        }

        let gone: Vec<anyhow::Error> = vec![
            vibelang_core::Error::ChannelClosed.into(),
            anyhow::Error::from(vibelang_core::Error::ChannelClosed)
                .context("mutation admission failed for attempt 1: message channel closed"),
        ];
        for error in gone {
            let outcome: Result<MutationReceipt> = Err(error);
            assert!(!watch_should_continue(&outcome), "{outcome:?}");
            assert!(watch_outcome_report(&outcome).contains("the runtime is gone"));
        }
    }

    #[tokio::test]
    async fn watch_continues_after_a_partial_delivered_by_the_receipt_stream() {
        let accepted = receipt(ReceiptState::Accepted {
            queue_position: Some(1),
        });
        let mut partial = watch_partial_receipt();
        partial.event_sequence = EventSequence::new(13).unwrap();
        let (send, updates) = mpsc::unbounded_channel();
        send.send(partial).unwrap();
        drop(send);
        let outcome = TrackedMutation {
            initial_receipt: accepted.clone(),
            updates,
            runtime: None,
        }
        .wait_terminal()
        .await;
        assert!(watch_should_continue(&outcome));

        // A receipt stream that closes before terminal truth is not proof the
        // runtime is gone: keep watching.
        let (send, updates) = mpsc::unbounded_channel::<MutationReceipt>();
        drop(send);
        let outcome = TrackedMutation {
            initial_receipt: accepted,
            updates,
            runtime: None,
        }
        .wait_terminal()
        .await;
        assert!(outcome.is_err());
        assert!(watch_should_continue(&outcome));
    }

    #[test]
    fn sync_failure_remains_structured_rejection() {
        let rejected = receipt(ReceiptState::Terminal(TerminalOutcome::Rejected(
            Rejected {
                phase: FailurePhase::BackendBarrier,
                code: "sync_timeout".into(),
                message: "backend barrier timed out".into(),
                rollback: RollbackState::NotNeeded,
                preserved_revision: Some(RevisionId::new(6).unwrap()),
            },
        )));
        let projection = receipt_projection(&rejected).join("\n");

        assert!(projection.contains("phase=BackendBarrier"));
        assert!(projection.contains("code=sync_timeout"));
        assert!(require_applied(rejected)
            .unwrap_err()
            .to_string()
            .contains("correct the cause before retrying"));
    }

    #[test]
    fn admission_rejection_never_asks_for_fence_acknowledgement() {
        let rejected = receipt(ReceiptState::Terminal(TerminalOutcome::Rejected(
            Rejected {
                phase: FailurePhase::Admission,
                code: "queue_full".into(),
                message: "the runtime mutation queue is full".into(),
                rollback: RollbackState::NotNeeded,
                preserved_revision: Some(RevisionId::new(6).unwrap()),
            },
        )));
        let error = require_applied(rejected).unwrap_err().to_string();

        assert!(error.contains("[queue_full]"));
        assert!(!error.contains("fence"));
        assert!(!error.contains("continue_best_effort"));
        assert!(error.contains("before retrying"));
    }

    #[test]
    fn cancellation_and_replacement_project_as_superseded() {
        for (reason, expected) in [
            (SupersessionReason::Cancelled, "reason=cancelled"),
            (SupersessionReason::Replaced, "reason=replaced"),
        ] {
            let superseded = receipt(ReceiptState::Terminal(TerminalOutcome::Superseded(
                Superseded {
                    reason,
                    by_revision: Some(RevisionId::new(8).unwrap()),
                },
            )));
            let projection = receipt_projection(&superseded).join("\n");

            assert!(projection.starts_with("SUPERSEDED"));
            assert!(projection.contains(expected));
            assert!(!projection.contains("APPLIED"));
            assert!(require_applied(superseded).is_err());
        }
    }

    #[test]
    fn rejected_attempt_retry_diagnostic_names_new_attempt() {
        let rejected = receipt(ReceiptState::Terminal(TerminalOutcome::Rejected(
            Rejected {
                phase: FailurePhase::Validate,
                code: "invalid_candidate".into(),
                message: "voice reference is missing".into(),
                rollback: RollbackState::NotNeeded,
                preserved_revision: Some(RevisionId::new(6).unwrap()),
            },
        )));
        let error = require_applied(rejected).unwrap_err().to_string();

        assert!(error.contains("correct the cause"));
        assert!(error.contains("new attempt"));
    }
}
