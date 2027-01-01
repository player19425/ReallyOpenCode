//! Native desktop notifications: Windows toast through a hidden PowerShell/WinRT call, `notify-send` on Linux.
//! Callers fall back to the terminal's OSC notification when the native one cannot start.

use std::process::{Command, Stdio};

/// Whether this build can try a native desktop notification before falling back to OSC.
pub const NATIVE: bool = cfg!(any(target_os = "windows", target_os = "linux"));

/// Escapes `text` for a PowerShell single-quoted string.
fn powershell_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The PowerShell script that posts a Windows toast (WinRT) for `title` / `message`.
fn windows_script(title: &str, message: &str) -> String {
    let (title, message) = (powershell_literal(title), powershell_literal(message));
    format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null; \
         $xml = New-Object Windows.Data.Xml.Dom.XmlDocument; \
         $xml.LoadXml('<toast><visual><binding template=\"ToastText02\"><text id=\"1\"></text><text id=\"2\"></text></binding></visual></toast>'); \
         $nodes = $xml.GetElementsByTagName('text'); \
         $nodes.Item(0).AppendChild($xml.CreateTextNode({title})) > $null; \
         $nodes.Item(1).AppendChild($xml.CreateTextNode({message})) > $null; \
         $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('OpenCode').Show($toast)"
    )
}

/// UTF-16LE bytes for `powershell -EncodedCommand`.
fn utf16le(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// Launches the native notification. True when the launcher process started; the actual delivery is up to the
/// desktop shell. Never opens a console window.
pub fn send(title: &str, message: &str) -> bool {
    if !NATIVE {
        return false;
    }
    send_platform(title, message)
}

#[cfg(target_os = "windows")]
fn send_platform(title: &str, message: &str) -> bool {
    use base64::Engine;
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = windows_script(title, message);
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16le(&script));
    Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-EncodedCommand", &encoded])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(target_os = "linux")]
fn send_platform(title: &str, message: &str) -> bool {
    Command::new("notify-send")
        .args(["--app-name", "OpenCode", "--", title, message])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn send_platform(_title: &str, _message: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_literals_escape_quotes() {
        assert_eq!(powershell_literal("O'Brien"), "'O''Brien'");
        assert_eq!(powershell_literal("plain"), "'plain'");
    }

    #[test]
    fn the_windows_script_carries_both_texts_as_data() {
        let script = windows_script("Demo's session", "It's done");
        assert!(script.contains("ToastNotificationManager"));
        assert!(script.contains("$nodes.Item(0)"));
        assert!(script.contains("$nodes.Item(1)"));
        assert!(!script.contains("CreateTextNode('Demo's"));
    }

    #[test]
    fn enough_utf16_units_are_produced_for_the_encoded_command() {
        let bytes = utf16le("abc");
        assert_eq!(bytes.len(), 6);
        assert_eq!(&bytes[..2], &[b'a', 0]);
    }
}
