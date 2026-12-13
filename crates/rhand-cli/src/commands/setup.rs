//! Guided setup is an explicit administrative action, separate from run admission.
use crate::{
    cli::SetupCommand,
    exit::{CliError, CliResult},
    render,
};
use rhand_core::{Failure, FailureClass, Harness, RunRequest};
use rhand_muse::{sandbox, Muse};
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

const PROFILE_DIRECTORY: &str = "/etc/apparmor.d";
const PARSER: &str = "/usr/sbin/apparmor_parser";
const GRANT: &str = "This grant follows the path, not the binary contents: the canonical directory/muse-bin-* pattern covers future releases and ANY suffix (including empty or unusual suffixes), for any local user able to execute them. It does not cover nonmatching siblings, subdirectory executables or resolved symlink targets outside the directory. Preflight is admission, not revocation: the loaded grant persists until --remove. Retained legacy exact grants require separate removal. Keep the writer boundary private throughout its lifetime.";
const SUDO_PROMPT: &str = "[sudo] password for %u (to install the Muse sandbox grant): ";
const REMOVE_SUDO_PROMPT: &str = "[sudo] password for %u (to remove the Muse sandbox grant): ";
const NEEDS_GRANT: &str =
    "Muse sandbox: needs a one-time sudo grant. Run in a terminal: rhand setup muse";
const WRITER_NOTICE: &str = "Keep the directory, its ancestors and matching files protected from untrusted writers. If that protection fails, an administrator must withdraw the grant with 'rhand setup muse --remove'; preflight checks do not revoke it.";

fn grant_line(directory: &Path) -> String {
    format!("Muse is blocked by this host's AppArmor restriction. Installing a persistent grant (sudo): any file matching \"{}\", now or later and with any suffix, may use user namespaces for whoever runs it, until 'rhand setup muse --remove'. Details: rhand setup muse --dry-run", directory.join("muse-bin-*").display())
}

fn legacy_note(count: usize) -> String {
    format!("Note: {count} older single-version grants remain installed. 'rhand setup muse --remove' removes only the new pattern grant; older grants require separate removal. Inspect them with 'rhand setup muse --dry-run'.")
}

fn setup_failed(reason: &str, next: &str) -> i32 {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    println!(
        "Muse sandbox: setup failed: {}. Next: {next}",
        reason.trim_end_matches('.')
    );
    1
}

// Values travel as positional arguments, never as shell source. Existing foreign
// content and symlinks are refused; one sudo process owns both write and load.
const APPLY: &str = r#"path=$1
profile=$2
remove=$3
directory=$4
parser=$5
verify_existing() {
  if [ -L "$path" ]; then echo "Refusing a symlink at $path" >&2; exit 1; fi
  if [ -e "$path" ] && ! printf '%s' "$profile" | cmp -s - "$path"; then
    echo "Refusing to replace/remove a profile not managed by this exact plan: $path" >&2; exit 1
  fi
}
verify_existing
if [ "$remove" = yes ]; then
  if [ ! -e "$path" ]; then exit 0; fi
  error=$(mktemp "$directory/.rhand-muse.XXXXXX")
  trap 'rm -f -- "$error"' EXIT
  if LC_ALL=C "$parser" -R "$path" 2>"$error"; then
    cat "$error" >&2
  else
    cat "$error" >&2
    if ! grep -Fq "Profile doesn't exist" "$error"; then
      echo "Unload failed; profile file remains at $path. Inspect the parser error before retrying." >&2; exit 1
    fi
  fi
  verify_existing
  rm -- "$path"
else
  if [ ! -e "$path" ]; then
    tmp=$(mktemp "$directory/.rhand-muse.XXXXXX")
    trap 'rm -f -- "$tmp"' EXIT
    printf '%s' "$profile" > "$tmp"
    chmod 0644 "$tmp"
    "$parser" -Q -K "$tmp"
    if ! ln -T -- "$tmp" "$path"; then
      verify_existing
      if [ ! -f "$path" ]; then echo "Could not install $path without clobbering another file" >&2; exit 1; fi
    fi
  fi
  verify_existing
  if ! "$parser" -r "$path"; then
    echo "Load failed; profile file remains at $path. Retry setup or use --remove for this directory/prefix." >&2; exit 1
  fi
fi
"#;

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn preflight_status(
    check: Option<&Result<(), Failure>>,
    verified_on_success: bool,
) -> &'static str {
    match check {
        Some(Ok(())) if verified_on_success => "allowed",
        Some(Ok(())) => "unverified",
        Some(Err(_)) => "refused",
        None => "unverified",
    }
}

fn sudo_program() -> &'static str {
    if cfg!(target_os = "linux") && Path::new("/usr/bin/sudo").is_file() {
        "/usr/bin/sudo"
    } else {
        "sudo"
    }
}

fn dry_run_exit(as_json: bool, requires_admin: bool) -> i32 {
    if as_json && requires_admin {
        2
    } else {
        0
    }
}

fn privileged_argv(path: &Path, profile: &str, remove: bool) -> serde_json::Value {
    json!([
        sudo_program(),
        format!(
            "--prompt={}",
            if remove {
                REMOVE_SUDO_PROMPT
            } else {
                SUDO_PROMPT
            }
        ),
        "/bin/sh",
        "-eu",
        "-c",
        APPLY,
        "rhand-muse-setup",
        path,
        profile,
        if remove { "yes" } else { "no" },
        PROFILE_DIRECTORY,
        PARSER
    ])
}

/// Discover exact old profiles without executing or requiring their old binaries.
/// A differing identity/content or symlink never receives a privileged removal plan.
fn legacy_plans(directory: &Path) -> Result<Vec<serde_json::Value>, CliError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(CliError::usage(format!(
                "Cannot enumerate legacy Muse profiles: {e}"
            )))
        }
    };
    let mut plans = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("rhand-muse-") || name.starts_with("rhand-muse-pattern-") {
            continue;
        }
        let path = entry.path();
        let mut plan = json!({"profile_path": path, "managed": false,
            "reason": "Foreign content, identity or symlink; no removal authorized", "privileged_argv": null});
        if entry.file_type()?.is_file() {
            let text = std::fs::read_to_string(&path)?;
            let binary = text
                .lines()
                .find(|line| line.starts_with("profile "))
                .and_then(|line| line.split('"').nth(1))
                .map(PathBuf::from);
            if let Some(binary) = binary {
                if let Ok((expected_path, expected)) = sandbox::legacy_profile(&binary) {
                    if expected_path.file_name() == path.file_name() && expected == text {
                        plan = json!({"profile_path": path, "binary": binary, "profile": text,
                            "managed": true, "privileged_argv": privileged_argv(&path, &text, true),
                            "note": "Separate exact legacy grant; not removed by pattern --remove. File presence does not prove loaded state."});
                    }
                }
            }
        }
        plans.push(plan);
    }
    plans.sort_by_key(|p| p["profile_path"].as_str().unwrap_or_default().to_owned());
    Ok(plans)
}

pub fn run(command: SetupCommand) -> CliResult {
    let SetupCommand::Muse {
        dry_run,
        verbose,
        remove,
        json: as_json,
    } = command;
    if remove && !cfg!(target_os = "linux") {
        return Err(CliError::usage("--remove only manages rhand's Linux Muse AppArmor profile; use Muse's native sandbox commands on Windows"));
    }
    let manifest = Muse.manifest();
    // An explicit native path is sufficient for withdrawal even after it disappeared.
    let binary = if remove {
        match std::env::var_os("RHAND_MUSE_BIN").filter(|s| !s.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => rhand_runtime::resolve_binary(&manifest).map_err(CliError::usage)?,
        }
    } else {
        rhand_runtime::resolve_binary(&manifest).map_err(CliError::usage)?
    };
    let binary = if remove {
        sandbox::resolve_removal_binary(&binary)
    } else {
        sandbox::resolve_binary(&binary)
    }
    .map_err(|e| CliError::usage(e.to_string()))?;
    let invoking_uid = unsafe { libc::geteuid() };
    let (permissions, path_failure) = if cfg!(target_os = "linux") {
        match rhand_runtime::sandbox::muse_path_permissions(&binary, invoking_uid, !remove) {
            Ok(permissions) => {
                let failure =
                    rhand_runtime::sandbox::permission_failure(&permissions, invoking_uid);
                (permissions, failure)
            }
            Err(failure) => (Vec::new(), Some(failure)),
        }
    } else {
        (Vec::new(), None)
    };
    let restriction = if cfg!(target_os = "linux") {
        sandbox::restriction()
            .map_err(|e| CliError::usage(format!("cannot read AppArmor restriction: {e}")))?
    } else {
        Some(false)
    };
    // Unsafe access blocks installing a grant, never withdrawing its exact profile.
    let mut warnings: Vec<String> = if remove {
        path_failure.as_ref().map(|failure| format!(
            "WARNING: {} Removal remains available; the script still requires exact managed profile bytes.", failure.message
        )).into_iter().collect()
    } else {
        Vec::new()
    };
    let path_failure = path_failure.filter(|_| !remove);
    let (profile_path, profile) = if cfg!(target_os = "linux")
        && (restriction == Some(true) || remove)
    {
        let (path, text) = sandbox::profile(&binary).map_err(|e| CliError::usage(e.to_string()))?;
        (Some(path), Some(text))
    } else {
        (None, None)
    };
    let request = RunRequest {
        harness: "muse".into(),
        ..Default::default()
    };
    let probe = if !remove && path_failure.is_none() {
        sandbox::probe(&request, &binary).map_err(|e| CliError::usage(e.to_string()))?
    } else {
        None
    };
    let env = std::env::vars().collect();
    let check = probe
        .as_ref()
        .map(|p| rhand_runtime::sandbox::check_muse(p, &env, true));
    let status = if path_failure.is_some() {
        "refused"
    } else {
        preflight_status(
            check.as_ref(),
            probe.as_ref().is_some_and(|p| p.verifies_sandbox),
        )
    };
    let human_command = if cfg!(target_os = "windows") {
        format!("\"{}\" sandbox windows setup", binary.display())
    } else {
        let prefix = std::env::var_os("RHAND_MUSE_BIN")
            .filter(|value| !value.is_empty())
            .map(|value| format!("RHAND_MUSE_BIN={} ", quote(&value.to_string_lossy())))
            .unwrap_or_default();
        format!(
            "{prefix}rhand setup muse{}",
            if remove { " --remove" } else { "" }
        )
    };
    let requires_admin = path_failure.is_none()
        && (cfg!(target_os = "windows")
            || (cfg!(target_os = "linux")
                && (if remove {
                    profile_path.as_ref().is_some_and(|p| p.exists())
                } else {
                    restriction == Some(true)
                        && (status != "allowed"
                            || !profile_path.as_ref().zip(profile.as_ref()).is_some_and(
                                |(path, expected)| {
                                    path.symlink_metadata().is_ok_and(|m| m.is_file())
                                        && std::fs::read_to_string(path)
                                            .is_ok_and(|text| text == *expected)
                                },
                            ))
                })));
    let mut failure = if path_failure.is_some() {
        path_failure.clone()
    } else if remove {
        None
    } else {
        check.as_ref().and_then(|r| r.as_ref().err()).cloned()
    };
    if requires_admin {
        let auth = if cfg!(target_os = "windows") {
            "Muse owns the elevated native setup; this path is unverified here"
        } else {
            "sudo will ask for authentication once; no system-wide settings are changed"
        };
        let mut admin = Failure::new(
            FailureClass::InvalidRequest,
            format!("A human must run {human_command}; {auth}."),
            "setup",
        );
        admin.native_code = Some("needs_admin".into());
        failure = Some(admin);
    }
    let directory = if profile_path.is_some() {
        Some(sandbox::install_directory(&binary).map_err(|e| CliError::usage(e.to_string()))?)
    } else {
        None
    };
    let attachment = directory
        .as_ref()
        .map(|dir| dir.join("muse-bin-*").display().to_string());
    let legacy_profiles = if cfg!(target_os = "linux") {
        legacy_plans(Path::new(PROFILE_DIRECTORY))?
    } else {
        Vec::new()
    };
    if !legacy_profiles.is_empty() {
        warnings.push("Legacy exact profiles are retained. Removing this pattern does not revoke their grants; inspect legacy_profiles and explicitly execute each verified managed removal plan.".into());
    }
    let plan = json!({
        "schema": "rhand.muse_setup/v1", "binary": binary, "restriction": restriction,
        "grant": GRANT, "invoking_uid": invoking_uid, "path_permissions": permissions, "warnings": warnings,
        "directory": directory, "attachment": attachment, "legacy_profiles": legacy_profiles,
        "profile_path": profile_path, "profile": profile, "remove": remove,
        "preflight": {"status": status, "failure": path_failure.as_ref().or_else(|| check.as_ref().and_then(|r| r.as_ref().err()))},
        "requires_admin": requires_admin, "human_command": human_command, "failure": failure,
        "privileged_argv": match (&profile_path, &profile) {
            (Some(path), Some(text)) if path_failure.is_none() => privileged_argv(path, text, remove),
            _ => serde_json::Value::Null,
        },
        "note": if cfg!(target_os = "windows") { "Windows path is unverified here. Run Muse's own `muse sandbox windows check` and `muse sandbox windows setup`." } else if cfg!(target_os = "macos") { "No setup needed. Seatbelt availability only; Muse's full native policy is unverified." } else { sandbox::restriction_note(restriction) }
    });
    if as_json {
        render::print_line(&plan)?;
    } else if cfg!(target_os = "linux") && !dry_run && !verbose && !remove {
        if let Some(failure) = &path_failure {
            setup_failed(&failure.message, "rhand setup muse --dry-run");
            return Ok(2);
        }
        if !requires_admin {
            return Ok(if status == "allowed" {
                println!("Muse sandbox: ready ({})", binary.display());
                0
            } else {
                setup_failed(
                    failure
                        .as_ref()
                        .map_or("sandbox preflight unverified", |f| &f.message),
                    "rhand setup muse --dry-run",
                );
                if status == "refused" {
                    1
                } else {
                    2
                }
            });
        }
    } else {
        println!("Muse sandbox: {status}\nBinary: {}", binary.display());
        if status != "allowed" || dry_run || verbose {
            println!("{}", plan["note"].as_str().unwrap());
        }
        if cfg!(target_os = "linux") {
            println!("{GRANT}");
            if let (Some(directory), Some(attachment)) = (&directory, &attachment) {
                println!(
                    "Directory: {}\nAttachment: {attachment}",
                    directory.display()
                );
            }
            for legacy in &legacy_profiles {
                println!("Legacy exact profile: {} (managed={}); inspect --json legacy_profiles for its separate removal plan", legacy["profile_path"], legacy["managed"]);
            }
            for path in &permissions {
                println!(
                    "Owner/mode: {} uid={} gid={} mode={}",
                    path.path.display(),
                    path.owner_uid,
                    path.owner_gid,
                    path.mode
                );
                for reason in [&path.group_write_reason, &path.acl_write_reason]
                    .into_iter()
                    .flatten()
                {
                    println!("  {reason}");
                }
            }
        }
        for warning in &warnings {
            println!("{warning}");
        }
        if status == "allowed" && !remove && !requires_admin {
            println!("No setup needed: the local sandbox probe passed.");
        }
        if (restriction == Some(true) && (requires_admin || dry_run || verbose)) || remove {
            println!(
                "\n{} the following profile at {}:\n{}",
                if remove {
                    "Unload and remove"
                } else {
                    "Install and load"
                },
                profile_path.as_ref().unwrap().display(),
                profile.as_ref().unwrap()
            );
        }
        if let Some(failure) = &failure {
            println!("{}", failure.message);
        }
        std::io::stdout().flush()?;
    }
    if path_failure.is_some() {
        return Ok(2);
    }
    if dry_run {
        return Ok(dry_run_exit(as_json, requires_admin));
    }
    if cfg!(target_os = "windows") && !as_json {
        if !std::io::stdin().is_terminal() {
            return Ok(2);
        }
        let _checked = std::process::Command::new(&binary)
            .args(["sandbox", "windows", "check"])
            .status()?;
        let setup = std::process::Command::new(&binary)
            .args(["sandbox", "windows", "setup"])
            .status()?;
        if !setup.success() {
            return Ok(1);
        }
        let checked = std::process::Command::new(&binary)
            .args(["sandbox", "windows", "check"])
            .status()?;
        return Ok(if checked.success() { 0 } else { 1 });
    }
    if requires_admin {
        if as_json {
            return Ok(2);
        }
        if !std::io::stdin().is_terminal()
            || (!remove
                && cfg!(target_os = "linux")
                && (!std::io::stdout().is_terminal()
                    || std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("/dev/tty")
                        .is_err()))
        {
            if !remove && cfg!(target_os = "linux") {
                println!("{NEEDS_GRANT}");
            }
            return Ok(2);
        }
        if !remove && cfg!(target_os = "linux") {
            let guard = rhand_runtime::sandbox::muse_path_permissions(&binary, invoking_uid, true)
                .and_then(|permissions| {
                    match rhand_runtime::sandbox::permission_failure(&permissions, invoking_uid) {
                        Some(failure) => Err(failure),
                        None => Ok(()),
                    }
                });
            if let Err(failure) = guard {
                return Ok(setup_failed(&failure.message, "rhand setup muse --dry-run"));
            }
            if !verbose && !legacy_profiles.is_empty() {
                println!("{}", legacy_note(legacy_profiles.len()));
            }
            // B1 disclosure stays immediately before sudo; full evidence is opt-in.
            println!(
                "{}",
                grant_line(directory.as_ref().expect("Linux grant directory"))
            );
            println!("{WRITER_NOTICE}");
            std::io::stdout().flush()?;
        }
        let result = std::process::Command::new(sudo_program())
            .args([
                format!(
                    "--prompt={}",
                    if remove {
                        REMOVE_SUDO_PROMPT
                    } else {
                        SUDO_PROMPT
                    }
                ),
                "/bin/sh".into(),
                "-eu".into(),
                "-c".into(),
                APPLY.into(),
                "rhand-muse-setup".into(),
            ])
            .arg(profile_path.as_ref().unwrap())
            .arg(profile.as_ref().unwrap())
            .arg(if remove { "yes" } else { "no" })
            .arg(PROFILE_DIRECTORY)
            .arg(PARSER)
            .stdin(std::process::Stdio::inherit())
            .output();
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                return Ok(setup_failed(
                    &error.to_string(),
                    "rhand setup muse --verbose",
                ))
            }
        };
        if verbose || remove {
            std::io::stdout().write_all(&result.stdout)?;
            std::io::stderr().write_all(&result.stderr)?;
        }
        if !result.status.success() {
            let reason = String::from_utf8_lossy(&result.stderr);
            return Ok(setup_failed(
                if reason.trim().is_empty() {
                    "sudo/apparmor_parser failed"
                } else {
                    &reason
                },
                "rhand setup muse --verbose",
            ));
        }
        if remove {
            println!("Removed {}", profile_path.as_ref().unwrap().display());
            return Ok(0);
        }
        let result = probe
            .as_ref()
            .map(|p| rhand_runtime::sandbox::check_muse(p, &env, true));
        match result {
            Some(Ok(())) => {
                println!(
                    "Muse sandbox: ready. Grant installed: {}",
                    profile_path.as_ref().unwrap().display()
                );
                return Ok(0);
            }
            Some(Err(failure)) => {
                return Ok(setup_failed(&failure.message, "rhand setup muse --verbose"));
            }
            None => {
                setup_failed(
                    "sandbox preflight unverified after loading the grant",
                    "rhand setup muse --verbose",
                );
                return Ok(2);
            }
        }
    }
    // Removing an already absent profile is idempotent, with no privilege prompt.
    if remove {
        return Ok(0);
    }
    Ok(if status == "allowed" {
        0
    } else if status == "refused" {
        1
    } else {
        2
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn install_discloses_scope_immediately_before_a_clear_password_prompt() {
        // Interactive sudo cannot run in tests: it would authenticate and load a kernel profile.
        assert_eq!(grant_line(Path::new("/home/u/.local/bin")), "Muse is blocked by this host's AppArmor restriction. Installing a persistent grant (sudo): any file matching \"/home/u/.local/bin/muse-bin-*\", now or later and with any suffix, may use user namespaces for whoever runs it, until 'rhand setup muse --remove'. Details: rhand setup muse --dry-run");
        assert_eq!(WRITER_NOTICE, "Keep the directory, its ancestors and matching files protected from untrusted writers. If that protection fails, an administrator must withdraw the grant with 'rhand setup muse --remove'; preflight checks do not revoke it.");
        assert_eq!(legacy_note(2), "Note: 2 older single-version grants remain installed. 'rhand setup muse --remove' removes only the new pattern grant; older grants require separate removal. Inspect them with 'rhand setup muse --dry-run'.");
        let argv = privileged_argv(Path::new("/etc/apparmor.d/example"), "profile", false);
        assert_eq!(
            argv[1],
            "--prompt=[sudo] password for %u (to install the Muse sandbox grant): "
        );
        let removal = privileged_argv(Path::new("/etc/apparmor.d/example"), "profile", true);
        assert_eq!(
            removal[1],
            "--prompt=[sudo] password for %u (to remove the Muse sandbox grant): "
        );
    }

    struct ScriptTest {
        root: tempfile::TempDir,
        directory: std::path::PathBuf,
        parser: std::path::PathBuf,
        profile: std::path::PathBuf,
    }

    impl ScriptTest {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let directory = root.path().join("profiles");
            std::fs::create_dir(&directory).unwrap();
            let parser = root.path().join("parser");
            // Kernel load/unload is forbidden in this builder; only the parser is fake.
            // The production shell script and all filesystem operations run for real.
            std::fs::write(&parser, r#"#!/bin/sh
set -eu
printf '%s\n' "$1" >> "$SCRIPT_TEST_ROOT/events"
case "$1" in
  -Q) if [ -f "$SCRIPT_TEST_ROOT/race" ]; then printf foreign > "$SCRIPT_TEST_ROOT/profiles/managed"; fi ;;
  -r) if [ -f "$SCRIPT_TEST_ROOT/fail-load" ]; then echo 'simulated load failure' >&2; exit 7; fi
      : > "$SCRIPT_TEST_ROOT/loaded" ;;
  -R) if [ -f "$SCRIPT_TEST_ROOT/fail-unload" ]; then echo 'Permission denied' >&2; exit 1; fi
      if [ ! -f "$SCRIPT_TEST_ROOT/loaded" ]; then echo "Profile doesn't exist" >&2; exit 1; fi
      rm "$SCRIPT_TEST_ROOT/loaded" ;;
  *) exit 9 ;;
esac
"#).unwrap();
            std::fs::set_permissions(&parser, std::fs::Permissions::from_mode(0o700)).unwrap();
            let profile = directory.join("managed");
            Self {
                root,
                directory,
                parser,
                profile,
            }
        }

        fn run(&self, remove: bool) -> std::process::Output {
            // Test-only replacement keeps even the pre-fix RED script away from /etc.
            let script = APPLY
                .replace(
                    "/usr/sbin/apparmor_parser",
                    &quote(self.parser.to_str().unwrap()),
                )
                .replace("/etc/apparmor.d", &quote(self.directory.to_str().unwrap()));
            assert!(!script.contains("/etc/apparmor.d"));
            std::process::Command::new("/bin/sh")
                .args(["-eu", "-c", &script, "rhand-test"])
                .arg(&self.profile)
                .arg("managed profile\n")
                .arg(if remove { "yes" } else { "no" })
                .arg(&self.directory)
                .arg(&self.parser)
                .env("SCRIPT_TEST_ROOT", self.root.path())
                .output()
                .unwrap()
        }

        fn mark(&self, name: &str) {
            std::fs::write(self.root.path().join(name), "").unwrap();
        }
    }

    #[test]
    fn real_script_install_reinstall_remove_and_absent_remove() {
        let test = ScriptTest::new();
        for _ in 0..2 {
            let out = test.run(false);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                std::fs::read_to_string(&test.profile).unwrap(),
                "managed profile\n"
            );
            assert_eq!(
                std::fs::metadata(&test.profile)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o644
            );
        }
        for _ in 0..2 {
            assert!(test.run(true).status.success());
            assert!(!test.profile.exists());
        }
    }

    #[test]
    fn real_script_refuses_foreign_content_and_late_creation_without_clobber() {
        let test = ScriptTest::new();
        std::fs::write(&test.profile, "foreign").unwrap();
        assert!(!test.run(false).status.success());
        assert!(!test.run(true).status.success());
        assert_eq!(std::fs::read_to_string(&test.profile).unwrap(), "foreign");
        let race = ScriptTest::new();
        race.mark("race");
        assert!(
            !race.run(false).status.success(),
            "a racing foreign file must not be replaced"
        );
        assert_eq!(std::fs::read_to_string(&race.profile).unwrap(), "foreign");
    }

    #[test]
    fn real_script_reports_the_profile_left_after_load_failure() {
        let test = ScriptTest::new();
        test.mark("fail-load");
        let out = test.run(false);
        assert!(!out.status.success());
        assert!(test.profile.exists());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("profile file remains"), "{error}");
        assert!(error.contains(test.profile.to_str().unwrap()), "{error}");
    }

    #[test]
    fn real_script_removes_an_existing_profile_that_is_not_loaded() {
        let test = ScriptTest::new();
        std::fs::write(&test.profile, "managed profile\n").unwrap();
        let out = test.run(true);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!test.profile.exists());
    }

    #[test]
    fn real_script_keeps_the_profile_when_unload_has_another_error() {
        let test = ScriptTest::new();
        assert!(test.run(false).status.success());
        test.mark("fail-unload");
        assert!(!test.run(true).status.success());
        assert!(test.profile.exists());
    }

    #[test]
    fn real_script_refuses_symlinks_for_install_and_remove() {
        let test = ScriptTest::new();
        let target = test.root.path().join("target");
        std::fs::write(&target, "managed profile\n").unwrap();
        std::os::unix::fs::symlink(&target, &test.profile).unwrap();
        for remove in [false, true] {
            let out = test.run(remove);
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("Refusing a symlink"));
            assert!(test.profile.is_symlink());
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "managed profile\n"
            );
        }
        assert!(
            !test.root.path().join("events").exists(),
            "parser must not receive a symlink"
        );
    }

    #[test]
    fn real_legacy_discovery_verifies_identity_bytes_and_never_follows_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let old_binary = root.path().join("muse-bin-removed-release");
        let (path, text) = sandbox::legacy_profile(&old_binary).unwrap();
        let managed = root.path().join(path.file_name().unwrap());
        std::fs::write(&managed, &text).unwrap();
        std::fs::write(root.path().join("rhand-muse-foreign"), "foreign content").unwrap();
        std::os::unix::fs::symlink(&managed, root.path().join("rhand-muse-symlink")).unwrap();
        let (pattern_path, pattern) = sandbox::profile(&old_binary).unwrap();
        std::fs::write(root.path().join(pattern_path.file_name().unwrap()), pattern).unwrap();
        let plans = legacy_plans(root.path()).unwrap();
        assert_eq!(plans.len(), 3);
        let verified: Vec<_> = plans.iter().filter(|p| p["managed"] == true).collect();
        assert_eq!(verified.len(), 1);
        assert_eq!(verified[0]["profile"], text);
        assert_eq!(verified[0]["binary"], old_binary.to_str().unwrap());
        assert_eq!(verified[0]["privileged_argv"][9], "yes");
        assert!(plans
            .iter()
            .filter(|p| p["managed"] == false)
            .all(|p| p["privileged_argv"].is_null()));
        // Differing bytes revoke plan eligibility, without deleting any file.
        std::fs::write(&managed, format!("{text}# foreign change\n")).unwrap();
        assert!(legacy_plans(root.path())
            .unwrap()
            .iter()
            .all(|p| p["managed"] == false));
    }

    #[test]
    fn availability_only_probe_success_stays_unverified() {
        assert_eq!(preflight_status(Some(&Ok(())), false), "unverified");
        assert_eq!(preflight_status(Some(&Ok(())), true), "allowed");
    }

    #[test]
    fn json_dry_run_keeps_the_needs_admin_exit_code() {
        for (json, admin, exit) in [
            (false, false, 0),
            (false, true, 0),
            (true, false, 0),
            (true, true, 2),
        ] {
            assert_eq!(dry_run_exit(json, admin), exit);
        }
    }

    #[test]
    fn setup_uses_the_system_sudo_path_when_available() {
        if cfg!(target_os = "linux") && Path::new("/usr/bin/sudo").is_file() {
            assert_eq!(sudo_program(), "/usr/bin/sudo");
        }
    }
    #[test]
    fn sudo_script_is_shell_syntax_valid_without_running_it() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-n"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(APPLY.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(quote("a'b"), "'a'\\''b'");
    }
    #[test]
    fn generated_profile_parses_without_root_or_kernel_load() {
        let parser = Path::new("/usr/sbin/apparmor_parser");
        if !parser.exists() {
            eprintln!("SKIP generated_profile_parses_without_root_or_kernel_load: /usr/sbin/apparmor_parser is not installed; no parser validation was performed");
            return;
        }
        let (_, text) = sandbox::profile(Path::new("/opt/muse-bin-test")).unwrap();
        let mut child = std::process::Command::new(parser)
            .args(["-Q", "-K"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
}
