use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus};

use zanei_collector::Capability;
use zanei_macos::permission::PermissionChecker;

use super::DoctorReport;
use crate::error::CliError;

mod call_transcription;

const CODESIGN: &str = "/usr/bin/codesign";
const OPEN: &str = "/usr/bin/open";

const BUNDLED_PERMISSION_NOTE: &str = "Accessibility lists the bundled app as `Zanei`. Input Monitoring may omit its row even after the permission-dialog grant takes effect; the recorder-reported `zanei doctor` result is authoritative. To manage a missing Input Monitoring row from System Settings, click `+` and add `Zanei.app`; the bundled entry persists. Remove a listed permission with its row toggle, or, while Zanei is still installed, stop Zanei and run `tccutil reset Accessibility dev.zanei.recorder` or `tccutil reset ListenEvent dev.zanei.recorder`.\n";
const UNBUNDLED_PERMISSION_NOTE: &str = "A raw `cargo install` executable can be omitted from these lists, and a manual `+` entry may not persist. Bundle-ID `tccutil` resets do not apply to it; use the bundled distribution for manageable, persistent entries.\n";

pub(super) fn print_human(
    report: &DoctorReport,
    executable: &Path,
    inspect_signature: bool,
    recording: bool,
) {
    let signature_warning = inspect_signature && lacks_persistent_signature(executable);
    print!(
        "{}",
        render_human(report, executable, signature_warning, recording)
    );
}

pub(super) fn render_human(
    report: &DoctorReport,
    executable: &Path,
    signature_warning: bool,
    recording: bool,
) -> String {
    let permission_target = permission_target_path(executable);
    let bundled = permission_target != executable;
    let mut output = String::from("PERMISSION       STATUS          REQUIRED FOR\n");
    output.push_str(&format!(
        "accessibility    {:<15} {}\n",
        report.capabilities.read_accessibility_tree.detail.status,
        report
            .capabilities
            .read_accessibility_tree
            .required_for
            .join(",")
    ));
    output.push_str(&format!(
        "input_monitoring {:<15} {}\n",
        report.capabilities.observe_input.detail.status,
        report.capabilities.observe_input.required_for.join(",")
    ));
    if let Some(automation) = &report.capabilities.automate_browser {
        output.push_str(&format!(
            "automation       {:<15} {}\n",
            automation.detail.status,
            automation
                .detail
                .target_bundle_id
                .expect("macOS automation detail has a target bundle ID")
        ));
    }
    if let Some(automation) = &report.capabilities.automate_safari {
        output.push_str(&format!(
            "safari_automation {:<14} {}\n",
            automation.detail.status,
            automation
                .detail
                .target_bundle_id
                .expect("macOS automation detail has a target bundle ID")
        ));
    }
    if report.content_snapshot {
        let (status, fallback) = report.capabilities.capture_screen.as_ref().map_or(
            ("-", "unknown: start the recorder to see it"),
            |capability| match capability.state {
                "available" => (capability.detail.status, "on"),
                "unavailable" => ("unavailable", "unavailable: requires macOS 14"),
                _ => (
                    capability.detail.status,
                    "off: Screen Recording not granted",
                ),
            },
        );
        output.push_str(&format!(
            "screen_recording {status:<15} optional; OCR fallback {fallback}\n"
        ));
    }
    let meeting = report.meeting_availability.as_ref();
    output.push_str(&call_transcription::rows(meeting));
    if report.reported_by_recorder {
        output.push_str("\nPermission status as reported by the running recorder.\n");
    } else {
        output.push_str(
            "\n(probed from this process — start the recorder to see its own permissions)\n",
        );
    }
    output.push_str(&format!("Store key: {}\n", report.store_key.describe()));
    output.push_str(&report.health.render_human());

    let chrome_automation_pending = report
        .capabilities
        .automate_browser
        .as_ref()
        .is_some_and(|capability| capability.detail.status == "not_determined");
    if chrome_automation_pending {
        output.push_str(
            "\nAutomation: macOS will show a permission dialog the first time Zanei contacts Chrome; no setup is needed in advance.\n",
        );
    }
    let safari_automation_pending = report
        .capabilities
        .automate_safari
        .as_ref()
        .is_some_and(|capability| capability.detail.status == "not_determined");
    if safari_automation_pending {
        output.push_str(
            "\nAutomation: macOS will show a permission dialog the first time Zanei contacts Safari; no setup is needed in advance.\n",
        );
    }

    if report.screen_recording_missing() {
        output.push_str(
            "\nScreen Recording (optional): macOS asks for it only once. To turn the OCR fallback on, run `zanei doctor --fix` to open its pane with the path on your clipboard, switch the row ON or add it with `+`, then run `zanei stop && zanei start`.\n",
        );
    }

    output.extend(call_transcription::guidance(meeting));

    let has_non_automation_missing = has_manual_permission_missing(&report.missing_permissions);
    let has_automation_missing = report
        .missing_permissions
        .iter()
        .any(|capability| capability.is_browser_automation());

    if has_automation_missing {
        output.push_str("\nTo grant browser Automation:\n");
        for capability in report
            .missing_permissions
            .iter()
            .filter(|capability| capability.is_browser_automation())
        {
            output.push_str(&automation_guidance(*capability));
        }
    }

    if !has_non_automation_missing {
        if let Some(pane) = report.missing_permissions.iter().find_map(|capability| {
            report
                .capabilities
                .get(*capability)
                .map(|report| report.detail.settings_url)
        }) {
            output.push_str(&format!("System Settings pane: {pane}\n"));
        }
        output.push('\n');
        if report.missing_permissions.is_empty() {
            output.push_str(permission_list_note(bundled));
        }
    } else {
        if let Some(pane) = report
            .missing_permissions
            .iter()
            .filter(|capability| !capability.is_browser_automation())
            .find_map(|capability| {
                report
                    .capabilities
                    .get(*capability)
                    .map(|report| report.detail.settings_url)
            })
        {
            output.push_str(&format!("\nSystem Settings pane: {pane}\n"));
        }
        output.push_str("\nTo grant Accessibility or Input Monitoring:\n");
        output.push_str(
            "  1. Run `zanei start` (`zanei stop && zanei start` if it is already running) so the recorder asks macOS for the permission.\n",
        );
        if bundled {
            output.push_str(
                "  2. Accessibility lists the bundled app as `Zanei`; switch that row ON.\n",
            );
        } else {
            output.push_str(
                "  2. In Accessibility, switch the executable's row ON if it is listed.\n",
            );
        }
        output.push_str(
            "  3. Input Monitoring may omit its row even after the dialog grant takes effect. The recorder-reported `zanei doctor` result is authoritative.\n",
        );
        output.push_str(
            "  4. To manage a missing row from System Settings, click `+`, press Command-Shift-G (⌘⇧G) or type one `~` in the file dialog to reveal the path field, paste this app or executable path, press Return, click Open, then switch the row ON.\n",
        );
        output.push_str(&format!("       {}\n", permission_target.display()));
        output.push_str(
            "Run `zanei doctor --fix` to open each missing pane with the path already on your clipboard.\n",
        );
        output.push_str(permission_list_note(bundled));
    }

    if signature_warning {
        output.push_str(
            "\nWarning: This build does not have a persistent code signature. Rebuilding it will reset previously granted macOS permissions.\n",
        );
    }

    output.push('\n');
    match (report.ok, recording, has_non_automation_missing) {
        (true, true, _) => {
            output.push_str("✓ All required permissions are granted. Recording is running.\n");
        }
        (true, false, _) => {
            if chrome_automation_pending || safari_automation_pending {
                output.push_str("✓ Permissions are ready. Run `zanei start` to begin recording.\n");
            } else {
                output.push_str(
                    "✓ All required permissions are granted. Run `zanei start` to begin recording.\n",
                );
            }
        }
        (false, true, true) => {
            output.push_str(
                "After granting the permissions, restart recording with `zanei stop && zanei start` so the recorder picks them up.\n",
            );
        }
        (false, false, true) => {
            output.push_str("After granting the permissions, run `zanei start`.\n");
        }
        (false, true, false) if has_automation_missing => output.push_str(
            "After enabling the listed Automation toggles, the recorder can use them on its next browser access.\n",
        ),
        (false, false, false) if has_automation_missing => {
            output.push_str("After enabling the listed Automation toggles, run `zanei start` to begin recording.\n");
        }
        (false, true, false) => output.push_str(
            "After granting the permissions, restart recording with `zanei stop && zanei start` so the recorder picks them up.\n",
        ),
        (false, false, false) => output.push_str("After granting the permissions, run `zanei start`.\n"),
    }
    output
}

pub(super) fn guide_granting(missing: &[Capability], executable: &Path) -> Result<(), CliError> {
    use std::io::{BufRead, Write};

    let permission_target = permission_target_path(executable);
    let bundled = permission_target != executable;
    let has_non_automation_missing = has_manual_permission_missing(missing);
    // macOS asks for Screen Recording only once, so restarting brings no dialog for it.
    let has_required_manual_missing = missing.iter().any(|capability| {
        matches!(
            capability,
            Capability::ReadAccessibilityTree | Capability::ObserveInput
        )
    });
    if has_non_automation_missing {
        copy_to_clipboard(&permission_target.display().to_string());
        reveal_in_finder(permission_target)?;
    }

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let checker = PermissionChecker::new();
    let total = missing.len();
    println!();
    if has_required_manual_missing {
        println!(
            "First run `zanei start` (`zanei stop && zanei start` if it is already running) so the recorder asks macOS for the permissions."
        );
    }
    if has_non_automation_missing {
        println!("Finder is showing the app or executable whose path is on your clipboard.");
    }
    for (index, permission) in missing.iter().enumerate() {
        checker.open_settings(permission)?;
        println!();
        println!(
            "[{}/{}] {} — System Settings is now open on the right pane. In that window:",
            index + 1,
            total,
            pane_title(permission)
        );
        if permission.is_browser_automation() {
            print!("{}", automation_guidance(*permission));
        } else if *permission == Capability::CaptureScreen {
            print!("{}", screen_recording_steps(bundled, permission_target));
        } else {
            if bundled {
                println!(
                    "  1. Accessibility lists the bundled app as `Zanei`; switch that row ON."
                );
            } else {
                println!("  1. In Accessibility, switch the executable's row ON if it is listed.");
            }
            println!(
                "  2. Input Monitoring may omit its row after a dialog grant. The recorder-reported `zanei doctor` result is authoritative."
            );
            println!("  3. To manage a missing row from this list, click the `+` button.");
            println!(
                "  4. In the file dialog press Command-V, then Return. (The path is on your clipboard:)"
            );
            println!("       {}", permission_target.display());
            println!("  5. Click Open, then switch the new row ON.");
            println!(
                "  Alternatively drag the revealed app or executable from Finder onto the list."
            );
        }
        if index + 1 < total {
            print!("Press Return when done to open the next pane... ");
            let _ = stdout.flush();
            let mut line = String::new();
            let _ = stdin.lock().read_line(&mut line);
        }
    }
    println!();
    if has_non_automation_missing {
        println!(
            "When every toggle is on, run `zanei stop && zanei start` (or `zanei start` if it is not running), then `zanei doctor` to confirm."
        );
        if has_required_manual_missing {
            println!("{}", permission_list_note(bundled).trim_end());
        }
    } else {
        println!(
            "After enabling the listed Automation toggles, run `zanei start` if recording is stopped, then `zanei doctor` to confirm."
        );
    }
    Ok(())
}

fn screen_recording_steps(bundled: bool, permission_target: &Path) -> String {
    let listed = if bundled {
        "If `Zanei` is listed, switch that row ON."
    } else {
        "If the executable is listed, switch its row ON."
    };
    format!(
        "  1. {listed}\n  2. Otherwise click `+`, press Command-V in the file dialog, then Return. (The path is on your clipboard:)\n       {}\n  3. Click Open, then switch the new row ON.\n  Screen Recording is optional: it turns on the OCR fallback for content snapshots.\n",
        permission_target.display()
    )
}

const fn permission_list_note(bundled: bool) -> &'static str {
    if bundled {
        BUNDLED_PERMISSION_NOTE
    } else {
        UNBUNDLED_PERMISSION_NOTE
    }
}

pub(super) fn permission_target_path(executable: &Path) -> &Path {
    let Some(macos_directory) = executable.parent() else {
        return executable;
    };
    let Some(contents_directory) = macos_directory.parent() else {
        return executable;
    };
    let Some(app_bundle) = contents_directory.parent() else {
        return executable;
    };
    if macos_directory
        .file_name()
        .is_some_and(|name| name == "MacOS")
        && contents_directory
            .file_name()
            .is_some_and(|name| name == "Contents")
        && app_bundle
            .extension()
            .is_some_and(|extension| extension == "app")
    {
        app_bundle
    } else {
        executable
    }
}

fn pane_title(capability: &Capability) -> String {
    match capability {
        Capability::ReadAccessibilityTree => "Accessibility".to_owned(),
        Capability::ObserveInput => "Input Monitoring".to_owned(),
        Capability::AutomateBrowser => {
            format!("Automation ({})", automation_target(*capability))
        }
        Capability::AutomateSafari => {
            format!("Automation ({})", automation_target(*capability))
        }
        Capability::CaptureScreen => "Screen Recording".to_owned(),
    }
}

fn automation_target(capability: Capability) -> &'static str {
    match capability {
        Capability::AutomateBrowser => "Google Chrome",
        Capability::AutomateSafari => "Safari",
        Capability::ReadAccessibilityTree
        | Capability::ObserveInput
        | Capability::CaptureScreen => unreachable!(),
    }
}

fn has_manual_permission_missing(missing: &[Capability]) -> bool {
    missing
        .iter()
        .any(|capability| !capability.is_browser_automation())
}

fn automation_guidance(capability: Capability) -> String {
    format!(
        "Automation ({}): In System Settings → Privacy & Security → Automation, find the app/executable running the recorder (which may differ from this diagnostic command) and switch its `{}` toggle ON.\n",
        automation_target(capability),
        automation_target(capability),
    )
}

fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    if let Ok(mut child) = Command::new("/usr/bin/pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

fn reveal_in_finder(target: &Path) -> Result<(), CliError> {
    reveal_in_finder_with(target, |program, arguments| {
        Command::new(program).args(arguments).status()
    })
}

fn reveal_in_finder_with(
    target: &Path,
    run: impl FnOnce(&str, &[&OsStr]) -> io::Result<ExitStatus>,
) -> Result<(), CliError> {
    let arguments = [OsStr::new("-R"), target.as_os_str()];
    let status = run(OPEN, &arguments).map_err(|source| CliError::FinderRevealLaunch {
        program: OPEN,
        path: target.to_path_buf(),
        source,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(CliError::FinderRevealFailed {
            program: OPEN,
            path: target.to_path_buf(),
            status,
        })
    }
}

fn lacks_persistent_signature(executable: &Path) -> bool {
    let Ok(output) = Command::new(CODESIGN)
        .args(["-dv"])
        .arg(executable)
        .output()
    else {
        return false;
    };
    let (Ok(stdout), Ok(stderr)) = (
        std::str::from_utf8(&output.stdout),
        std::str::from_utf8(&output.stderr),
    ) else {
        return false;
    };
    output_indicates_non_persistent_signature(stdout)
        || output_indicates_non_persistent_signature(stderr)
}

pub(super) fn output_indicates_non_persistent_signature(output: &str) -> bool {
    output.lines().any(|line| {
        let line = line.trim();
        line == "Signature=adhoc"
            || line.contains("(adhoc")
            || line.contains("code object is not signed at all")
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::ExitStatus;

    use super::{OPEN, permission_list_note, permission_target_path, reveal_in_finder_with};
    use tempfile::TempDir;

    #[test]
    fn bundled_permission_reset_note_requires_zanei_to_still_be_installed() {
        assert!(permission_list_note(true).contains("while Zanei is still installed"));
    }

    #[test]
    fn symlinked_executable_resolves_to_app_root_for_finder_reveal() {
        let directory = TempDir::new().expect("permission target fixture");
        let app = directory.path().join("Zanei.app");
        let executable = app.join("Contents/MacOS/zanei");
        fs::create_dir_all(executable.parent().expect("bundle executable parent"))
            .expect("create bundle executable parent");
        fs::write(&executable, b"fixture").expect("write bundle executable");
        let symlink_path = directory.path().join("bin/zanei");
        fs::create_dir_all(symlink_path.parent().expect("symlink parent"))
            .expect("create symlink parent");
        symlink(&executable, &symlink_path).expect("create executable symlink");

        let resolved = crate::executable::canonicalize_or_original(&symlink_path);
        let permission_target = permission_target_path(&resolved);
        let expected_app = fs::canonicalize(&app).expect("canonical app fixture");

        assert_eq!(permission_target, expected_app);
        reveal_in_finder_with(permission_target, |program, arguments| {
            assert_eq!(program, OPEN);
            assert_eq!(arguments, ["-R".as_ref(), expected_app.as_os_str()]);
            Ok(ExitStatus::from_raw(0))
        })
        .expect("Finder reveal command");
    }

    #[test]
    fn symlinked_unbundled_executable_resolves_to_the_executable_itself() {
        let directory = TempDir::new().expect("raw executable fixture");
        let executable = directory.path().join("libexec/zanei");
        fs::create_dir_all(executable.parent().expect("executable parent"))
            .expect("create executable parent");
        fs::write(&executable, b"fixture").expect("write executable");
        let symlink_path = directory.path().join("bin/zanei");
        fs::create_dir_all(symlink_path.parent().expect("symlink parent"))
            .expect("create symlink parent");
        symlink(&executable, &symlink_path).expect("create executable symlink");

        let resolved = crate::executable::canonicalize_or_original(&symlink_path);

        assert_eq!(permission_target_path(&resolved), resolved);
    }

    #[test]
    fn finder_reveal_surfaces_command_launch_failure() {
        let target = Path::new("/Applications/Zanei.app");

        let error = reveal_in_finder_with(target, |_, _| {
            Err(std::io::Error::other("fixture launch failure"))
        })
        .expect_err("Finder reveal must fail");

        assert!(matches!(
            error,
            crate::error::CliError::FinderRevealLaunch { .. }
        ));
    }

    #[test]
    fn finder_reveal_surfaces_unsuccessful_exit_status() {
        let target = Path::new("/Applications/Zanei.app");

        let error = reveal_in_finder_with(target, |_, _| Ok(ExitStatus::from_raw(1 << 8)))
            .expect_err("Finder reveal must fail");

        assert!(matches!(
            error,
            crate::error::CliError::FinderRevealFailed { .. }
        ));
    }
}

#[cfg(test)]
#[path = "render/tests.rs"]
mod automation_tests;
