use std::io::Write;

use chrono::Utc;
use tracing_subscriber::EnvFilter;

pub fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,tower_http=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// Emit a Node-style timestamped log line to stdout (newlines escaped as `\n`).
pub fn log(message: &str) {
    let ts = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let escaped = message.replace('\n', "\\n");
    let _ = writeln!(std::io::stdout(), "{ts} {escaped}");
}

/// Emit a Node-style fatal error line to stderr so operators and log wrappers catch it.
pub fn log_fatal(message: &str) {
    let ts = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let escaped = message.replace('\n', "\\n");
    let _ = writeln!(std::io::stderr(), "{ts} {escaped}");
}
