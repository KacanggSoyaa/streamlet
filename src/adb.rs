//! Android Debug Bridge (ADB) discovery and USB reverse-tunnel helpers.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: Option<String>,
}

impl AdbDevice {
    pub fn is_ready(&self) -> bool {
        self.state == "device"
    }

    pub fn label(&self) -> String {
        let name = self.model.as_deref().unwrap_or(&self.serial);
        if self.is_ready() {
            if self.model.is_some() {
                format!("{name} ({})", self.serial)
            } else {
                self.serial.clone()
            }
        } else {
            format!("{name} ({})", self.state)
        }
    }
}

/// Active `adb reverse` port forward; removes the forward when dropped.
pub struct AdbTunnel {
    adb: PathBuf,
    serial: String,
    device_port: u16,
}

impl AdbTunnel {
    pub fn open(adb: &Path, serial: &str, device_port: u16, host_port: u16) -> Result<Self, String> {
        let out = adb_command(adb)
            .args([
                "-s",
                serial,
                "reverse",
                &format!("tcp:{device_port}"),
                &format!("tcp:{host_port}"),
            ])
            .output()
            .map_err(|e| format!("Failed to run adb: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let detail = if stderr.is_empty() { stdout } else { stderr };
            return Err(if detail.is_empty() {
                format!("adb reverse failed ({})", out.status)
            } else {
                format!("adb reverse failed: {detail}")
            });
        }
        Ok(Self {
            adb: adb.to_path_buf(),
            serial: serial.to_string(),
            device_port,
        })
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }
}

impl Drop for AdbTunnel {
    fn drop(&mut self) {
        let _ = adb_command(&self.adb)
            .args([
                "-s",
                &self.serial,
                "reverse",
                "--remove",
                &format!("tcp:{}", self.device_port),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn adb_command(adb: &Path) -> Command {
    let mut cmd = Command::new(adb);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Finds `adb.exe` next to our binary, in standard Android SDK locations, or on `PATH`.
pub fn find_adb() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            candidates.push(dir.join("adb.exe"));
        }
    }
    candidates.push(PathBuf::from("adb.exe"));
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local_app_data)
                .join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join("adb.exe"),
        );
    }
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    let on_path = adb_command(Path::new("adb"))
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    on_path.then(|| PathBuf::from("adb"))
}

pub fn list_devices(adb: &Path) -> Result<Vec<AdbDevice>, String> {
    let out = adb_command(adb)
        .args(["devices", "-l"])
        .output()
        .map_err(|e| format!("Could not run adb: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("adb devices failed ({})", out.status)
        } else {
            err
        });
    }
    Ok(parse_devices_output(&String::from_utf8_lossy(&out.stdout)))
}

pub fn open_url_on_device(adb: &Path, serial: &str, url: &str) -> Result<(), String> {
    let out = adb_command(adb)
        .args([
            "-s",
            serial,
            "shell",
            "am",
            "start",
            "-a",
            "android.intent.action.VIEW",
            "-d",
            url,
        ])
        .output()
        .map_err(|e| format!("Could not run adb: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("Failed to open browser on device ({})", out.status)
        } else {
            err
        });
    }
    Ok(())
}

pub fn parse_devices_output(output: &str) -> Vec<AdbDevice> {
    let mut devices = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("List of devices")
            || line.starts_with('*')
        {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        let mut model = None;
        for token in parts {
            if let Some(raw) = token.strip_prefix("model:") {
                if !raw.is_empty() {
                    model = Some(raw.replace('_', " "));
                }
            }
        }
        devices.push(AdbDevice {
            serial: serial.to_string(),
            state: state.to_string(),
            model,
        });
    }
    devices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_devices_list() {
        let sample = "\
* daemon not running; starting now at tcp:5037
* daemon started successfully
List of devices attached
RF8M12345AB\tdevice product:beyond1q model:SM_G973F device:beyond1 transport_id:1
emulator-5554          unauthorized usb:1-2
192.168.1.44:5555      offline transport_id:3
";
        let list = parse_devices_output(sample);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].serial, "RF8M12345AB");
        assert!(list[0].is_ready());
        assert_eq!(list[0].model.as_deref(), Some("SM G973F"));
        assert_eq!(list[0].label(), "SM G973F (RF8M12345AB)");

        assert_eq!(list[1].serial, "emulator-5554");
        assert!(!list[1].is_ready());
        assert_eq!(list[1].state, "unauthorized");
        assert_eq!(list[1].label(), "emulator-5554 (unauthorized)");

        assert_eq!(list[2].state, "offline");
    }
}
