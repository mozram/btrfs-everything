use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::config::IgnoreRules;

pub fn emit_watch_ready(
    search_root: &Path,
    mount_points: &[PathBuf],
    watch_anchors: &[PathBuf],
    rename_events_supported: bool,
    ignored_paths: &IgnoreRules,
) -> io::Result<()> {
    let mut output = String::from("{\"type\":\"watch_ready\",\"protocol_version\":1");
    append_path(&mut output, "search_root", search_root, true);
    output.push_str(",\"mount_points\":[");
    for (index, mount_point) in mount_points.iter().enumerate() {
        if index != 0 {
            output.push(',');
        }
        output.push('{');
        append_path(&mut output, "path", mount_point, false);
        output.push('}');
    }
    output.push_str("],\"watch_anchors\":[");
    for (index, anchor) in watch_anchors.iter().enumerate() {
        if index != 0 {
            output.push(',');
        }
        output.push('{');
        append_path(&mut output, "path", anchor, false);
        output.push('}');
    }
    output.push_str(&format!(
        "],\"rename_events_supported\":{rename_events_supported},\"ignored_paths\":["
    ));
    for (index, ignored_path) in ignored_paths.paths().enumerate() {
        if index != 0 {
            output.push(',');
        }
        output.push('{');
        append_path(&mut output, "path", ignored_path, false);
        output.push('}');
    }
    output.push_str("]}");
    emit_line(&output)
}

pub fn emit_created(path: &Path) -> io::Result<()> {
    emit_path_event("created", path)
}

pub fn emit_deleted(path: &Path) -> io::Result<()> {
    emit_path_event("deleted", path)
}

pub fn emit_renamed(old_path: &Path, new_path: &Path) -> io::Result<()> {
    let mut output = String::from("{\"type\":\"renamed\"");
    append_path(&mut output, "old_path", old_path, true);
    append_path(&mut output, "new_path", new_path, true);
    output.push('}');
    emit_line(&output)
}

pub fn emit_resync_required(path: &Path, reason: &str) -> io::Result<()> {
    let mut output = String::from("{\"type\":\"resync_required\"");
    append_path(&mut output, "path", path, true);
    output.push_str(",\"reason\":");
    output.push_str(&json_string(reason));
    output.push('}');
    emit_line(&output)
}

pub fn emit_error(code: &str, message: &str, resync_required: bool) -> io::Result<()> {
    emit_line(&format!(
        "{{\"type\":\"error\",\"code\":{},\"message\":{},\"resync_required\":{resync_required}}}",
        json_string(code),
        json_string(message)
    ))
}

fn emit_path_event(event_type: &str, path: &Path) -> io::Result<()> {
    let mut output = format!("{{\"type\":{}", json_string(event_type));
    append_path(&mut output, "path", path, true);
    output.push('}');
    emit_line(&output)
}

fn append_path(output: &mut String, field: &str, path: &Path, prepend_comma: bool) {
    if prepend_comma {
        output.push(',');
    }
    let bytes = path.as_os_str().as_bytes();
    let display = path.to_string_lossy();
    output.push_str(&json_string(field));
    output.push(':');
    output.push_str(&json_string(&display));
    if std::str::from_utf8(bytes).is_err() {
        output.push(',');
        output.push_str(&json_string(&format!("{field}_bytes_hex")));
        output.push(':');
        output.push_str(&json_string(&hex_encode(bytes)));
    }
}

fn json_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character <= '\u{1f}' => {
                use std::fmt::Write as _;
                let _ = write!(escaped, "\\u{:04x}", character as u32);
            }
            character => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn emit_line(line: &str) -> io::Result<()> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    writeln!(output, "{line}")?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn json_string_escapes_control_characters() {
        assert_eq!(json_string("a\n\"b"), "\"a\\n\\\"b\"");
    }

    #[test]
    fn invalid_utf8_paths_get_lossless_hex_field() {
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/bad\xff"));
        let mut output = String::from("{\"type\":\"created\"");
        append_path(&mut output, "path", path, true);
        output.push('}');
        assert!(output.contains("\"path_bytes_hex\":\"2f746d702f626164ff\""));
    }
}
