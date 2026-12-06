use std::sync::OnceLock;

#[derive(Clone, Copy)]
pub enum LogLevel {
    Warning,
    Error,
}

#[derive(Clone)]
pub struct LogEvent {
    pub level: LogLevel,
    pub source: &'static str,
    /// The static sentence. Diagnostics group on this, never on format arguments.
    pub template: &'static str,
    /// A short sanitized fact the template cannot name. Empty when the template
    /// is the whole log.
    pub detail: String,
}

type Sink = Box<dyn Fn(LogEvent) + Send + Sync>;
static SINK: OnceLock<Sink> = OnceLock::new();

pub fn install_log_sink(sink: impl Fn(LogEvent) + Send + Sync + 'static) {
    if SINK.set(Box::new(sink)).is_ok() {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let source = info
                .location()
                .and_then(|location| location.file().rsplit(['/', '\\']).next())
                .unwrap_or("panic");
            capture_log(LogEvent {
                level: LogLevel::Error,
                source,
                template: "A server task panicked.",
                detail: String::new(),
            });
            previous(info);
        }));
    }
}

#[doc(hidden)]
pub fn capture_log(event: LogEvent) {
    if let Some(sink) = SINK.get() {
        sink(event);
    }
}

/// Keeps a fact that may contain spaces (an error sentence, a panic's first
/// line). Anything else becomes a space, and the result is capped, so a value
/// cannot inject markup or grow a diagnostics row without bound.
pub fn log_detail(text: &str) -> String {
    let mut out = String::new();
    let mut spaced = false;
    for ch in text.chars() {
        if out.len() >= 160 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/' | ':' | '-') {
            if spaced && !out.is_empty() {
                out.push(' ');
            }
            spaced = false;
            out.push(ch);
        } else {
            spaced = true;
        }
    }
    out
}

/// Keeps a name only when it is already a short identifier. A client-supplied
/// event that is not one becomes `unlisted`, so it cannot open a new
/// diagnostics row per payload.
pub fn log_identifier(text: &str) -> String {
    if !text.is_empty()
        && text.len() <= 80
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '/' | ':' | '-'))
    {
        text.to_owned()
    } else {
        "unlisted".to_owned()
    }
}

#[macro_export]
macro_rules! server_log {
    ($level:ident, $template:literal => $format:literal, detail: $detail:expr $(, $($arguments:tt)*)?) => {{
        let detail = ::std::string::ToString::to_string(&$detail);
        ::std::eprintln!($format $(, $($arguments)*)?);
        $crate::capture_log($crate::LogEvent {
            level: $crate::LogLevel::$level,
            source: ::std::module_path!(),
            template: $template,
            detail,
        });
    }};
    ($level:ident, $template:literal => $format:literal $($arguments:tt)*) => {
        $crate::server_log!($level, $template => $format, detail: "" $($arguments)*)
    };
    ($level:ident, $template:literal $($arguments:tt)*) => {
        $crate::server_log!($level, $template => $template $($arguments)*)
    };
}
