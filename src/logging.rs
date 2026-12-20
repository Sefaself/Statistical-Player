//! Structured logging and panic reporting.
//!
//! Configures `tracing` with non-blocking daily rolling file logging
//! and console output, plus a panic hook that logs backtraces.

use std::fs;
use std::panic;
use std::path::PathBuf;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{
    EnvFilter, Layer, filter::LevelFilter, layer::SubscriberExt, util::SubscriberInitExt,
};

const DEFAULT_LOG_FILTER: &str =
    "info,wgpu=warn,wgpu_core=warn,wgpu_hal=warn,naga=warn,eframe=warn,egui=warn,lofty=error";

const FILE_SUPPRESSED_TARGETS: [&str; 3] = ["wgpu_core=warn", "wgpu_hal=warn", "naga=warn"];

/// Builds an `EnvFilter` from an optional `RUST_LOG` value.
/// When `suppress_gpu_noise` is true (used for the file layer), GPU/shader crates
/// are clamped to `warn` even if `RUST_LOG=trace` is set.
fn build_env_filter(rust_log: Option<&str>, suppress_gpu_noise: bool) -> EnvFilter {
    let mut filter = match rust_log {
        Some(val) if !val.trim().is_empty() => EnvFilter::builder()
            .with_default_directive(LevelFilter::INFO.into())
            .parse_lossy(val),
        _ => EnvFilter::new(DEFAULT_LOG_FILTER),
    };

    if suppress_gpu_noise {
        for directive in FILE_SUPPRESSED_TARGETS {
            if let Ok(parsed) = directive.parse() {
                filter = filter.add_directive(parsed);
            }
        }
    }

    filter
}

/// Initializes the logging system. Returns a `WorkerGuard` that must be held alive
/// until program exit to ensure all buffered log events are flushed to disk.
pub fn init_logging(log_dir: Option<PathBuf>) -> Option<WorkerGuard> {
    let rust_log = std::env::var(EnvFilter::DEFAULT_ENV).ok();
    let console_filter = build_env_filter(rust_log.as_deref(), false);

    // Console layer (stderr with ANSI colors)
    let console_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_thread_names(true)
        .with_filter(console_filter);

    if let Some(dir) = log_dir {
        let _ = fs::create_dir_all(&dir);
        match RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("player.log")
            .max_log_files(3)
            .build(&dir)
        {
            Ok(file_appender) => {
                let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
                let file_filter = build_env_filter(rust_log.as_deref(), true);

                let file_layer = tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_target(true)
                    .with_thread_names(true)
                    .with_writer(non_blocking)
                    .with_filter(file_filter);

                tracing_subscriber::registry()
                    .with(console_layer)
                    .with(file_layer)
                    .init();

                tracing::info!("Logging initialized. Log directory: {}", dir.display());
                return Some(guard);
            }
            Err(err) => {
                eprintln!(
                    "Failed to initialize file logger in {}: {}",
                    dir.display(),
                    err
                );
            }
        }
    }

    tracing_subscriber::registry().with(console_layer).init();
    tracing::info!("Logging initialized (console only)");
    None
}

/// Installs a panic hook that logs crash details and backtraces before exiting.
pub fn install_panic_hook(log_dir: Option<PathBuf>) {
    let default_hook = panic::take_hook();

    panic::set_hook(Box::new(move |panic_info| {
        let backtrace = std::backtrace::Backtrace::capture();
        let location = panic_info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "unknown location".to_string());

        let message = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "Box<Any> payload (unknown panic message)".to_string()
        };

        let report = format!(
            "FATAL PANIC in Statistical Player!\n\
             Location:  {}\n\
             Message:   {}\n\
             Backtrace:\n{}\n",
            location, message, backtrace
        );

        eprintln!("{}", report);
        tracing::error!("{}", report);

        if let Some(ref dir) = log_dir {
            let crash_file = dir.join("crash.log");
            let _ = fs::create_dir_all(dir);
            let _ = fs::write(crash_file, &report);
        }

        default_hook(panic_info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    struct BufWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for SharedBuf {
        type Writer = BufWriter;

        fn make_writer(&'a self) -> Self::Writer {
            BufWriter(Arc::clone(&self.0))
        }
    }

    fn capture_logs(
        rust_log: Option<&str>,
        suppress_gpu_noise: bool,
        emit: impl FnOnce(),
    ) -> String {
        let buf = SharedBuf::default();
        let filter = build_env_filter(rust_log, suppress_gpu_noise);
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(buf.clone())
            .with_filter(filter);
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, emit);
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn default_filter_blocks_noisy_crates_and_allows_app_info() {
        let output = capture_logs(None, true, || {
            tracing::trace!(target: "wgpu_core::command::render", "drop trace");
            tracing::info!(target: "eframe::native::run", "drop eframe info");
            tracing::info!(target: "egui", "drop egui info");
            tracing::info!(target: "wgpu", "drop wgpu info");
            tracing::info!(target: "wgpu_hal", "drop wgpu_hal info");
            tracing::info!(target: "naga", "drop naga info");
            tracing::warn!(target: "lofty", "drop lofty warn");
            tracing::error!(target: "lofty", "keep lofty error");
            tracing::warn!(target: "wgpu_core", "keep wgpu_core warn");
            tracing::info!(target: "statistical_player", "keep app info");
        });

        assert!(!output.contains("drop trace"));
        assert!(!output.contains("drop eframe info"));
        assert!(!output.contains("drop egui info"));
        assert!(!output.contains("drop wgpu info"));
        assert!(!output.contains("drop wgpu_hal info"));
        assert!(!output.contains("drop naga info"));
        assert!(!output.contains("drop lofty warn"));
        assert!(output.contains("keep lofty error"));
        assert!(output.contains("keep wgpu_core warn"));
        assert!(output.contains("keep app info"));
    }

    #[test]
    fn file_layer_clamps_gpu_crates_even_when_rust_log_is_trace() {
        let output = capture_logs(Some("trace"), true, || {
            tracing::trace!(target: "wgpu_core::command::render", "drop wgpu_core trace");
            tracing::debug!(target: "wgpu_hal::vulkan", "drop wgpu_hal debug");
            tracing::info!(target: "naga::front", "drop naga info");
            tracing::warn!(target: "wgpu_core", "keep wgpu_core warn");
            tracing::trace!(target: "statistical_player", "keep app trace");
        });

        assert!(!output.contains("drop wgpu_core trace"));
        assert!(!output.contains("drop wgpu_hal debug"));
        assert!(!output.contains("drop naga info"));
        assert!(output.contains("keep wgpu_core warn"));
        assert!(output.contains("keep app trace"));
    }

    #[test]
    fn rolling_appender_builder_accepts_max_log_files_3() {
        let dir = std::env::temp_dir().join(format!(
            "statistical_player_log_test_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let appender = RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("player.log")
            .max_log_files(3)
            .build(&dir);
        assert!(appender.is_ok());
        let _ = fs::remove_dir_all(&dir);
    }
}
