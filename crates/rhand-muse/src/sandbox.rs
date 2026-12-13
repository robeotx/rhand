//! Pure sandbox plans; process execution belongs to rhand-runtime / the setup CLI.
use rhand_core::*;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const ACTIVE_BINARY: &str = "active_binary() {";
const V4_ACTIVE_BINARY_BODY: [&str; 7] = [
    r#"local dir="$1""#,
    "local version",
    r#"version="""#,
    r#"[[ ! -r "$dir/.muse-version" ]] || version="$(<"$dir/.muse-version")""#,
    r#"[[ "$version" =~ $version_pattern ]] || return 1"#,
    r#"printf '%s/muse-bin-%s\n' "$dir" "$version""#,
    "}",
];

#[derive(PartialEq, Eq)]
enum LauncherSelection {
    LegacyV3,
    V4,
}

fn launcher_selection(text: &str) -> Result<Option<(LauncherSelection, &str)>, RhandError> {
    if !text.starts_with("#!/") {
        return Ok(None);
    }
    let version = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("launcher_version="))
        .map(|value| value.trim().trim_matches(['"', '\'']))
        .filter(|value| !value.is_empty() && value.len() <= 128)
        .unwrap_or("unknown");
    let mut lines = text.lines().map(str::trim);
    if lines.any(|line| line == ACTIVE_BINARY)
        && lines
            .by_ref()
            .take(V4_ACTIVE_BINARY_BODY.len())
            .eq(V4_ACTIVE_BINARY_BODY)
        && !lines.any(|line| line == ACTIVE_BINARY)
    {
        return Ok(Some((LauncherSelection::V4, version)));
    }
    // The exact historical v3 body is unavailable; keep its existing marker check.
    if text.contains("launcher_version=\"3\"") && text.contains(ACTIVE_BINARY) {
        return Ok(Some((LauncherSelection::LegacyV3, version)));
    }
    if text.contains("MUSE_CHANNEL")
        || text.contains("launcher_version=")
        || text.contains(ACTIVE_BINARY)
    {
        return Err(RhandError::Config(format!("unrecognized Muse launcher version {version:?}; set RHAND_MUSE_BIN to the installed versioned native Muse executable so sandbox admission can check exactly what will launch")));
    }
    Ok(None)
}

fn v4_release_version(version: &str) -> bool {
    let Some((release, revision)) = version.split_once("-R") else {
        return false;
    };
    let release = release.split('.');
    let revision = revision.split('.');
    release.clone().count() == 3
        && revision.clone().count() <= 2
        && release
            .chain(revision)
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Pin the native executable selected by a recognized Muse launcher.
/// Running the pinned executable prevents a background auto-update changing it after admission.
pub fn resolve_binary(path: &Path) -> Result<PathBuf, RhandError> {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut prefix = Vec::new();
    if let Ok(file) = fs::File::open(&path) {
        file.take(65_536).read_to_end(&mut prefix)?;
    }
    if !prefix.starts_with(b"#!/") {
        return Ok(path);
    }
    let text = String::from_utf8_lossy(&prefix);
    let Some((selection, launcher_version)) = launcher_selection(&text)? else {
        return Ok(path);
    };
    let dir = path.parent().ok_or_else(|| {
        RhandError::Config(format!(
            "Muse launcher version {launcher_version:?} has no parent"
        ))
    })?;
    let version_path = dir.join(".muse-version");
    let version = fs::read_to_string(&version_path).map_err(|error| {
        RhandError::Config(format!("Muse launcher version {launcher_version:?} cannot read {}: {error}; reinstall Muse or set RHAND_MUSE_BIN to its native executable", version_path.display()))
    })?;
    let version = match selection {
        LauncherSelection::LegacyV3 => version.trim(),
        // Shell command substitution strips trailing newlines only.
        LauncherSelection::V4 => version.trim_end_matches('\n'),
    };
    if version.is_empty()
        || version.len() > 128
        || !version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
        || (selection == LauncherSelection::V4 && !v4_release_version(version))
    {
        return Err(RhandError::Config(format!("Muse .muse-version is invalid for launcher version {launcher_version:?}; reinstall Muse or set RHAND_MUSE_BIN to its native executable")));
    }
    let selected = dir.join(format!("muse-bin-{version}"));
    let selection_error = |error| {
        RhandError::Config(format!("Muse launcher version {launcher_version:?} cannot resolve {}: {error}; reinstall Muse or set RHAND_MUSE_BIN to its native executable", selected.display()))
    };
    let canonical = selected.canonicalize().map_err(selection_error)?;
    if canonical.parent() != Some(dir)
        || !fs::symlink_metadata(&selected)
            .map_err(selection_error)?
            .is_file()
    {
        return Err(RhandError::Config(format!("Muse launcher version {launcher_version:?} selected a symlink, a non-regular file, or a binary outside its canonical installation directory")));
    }
    Ok(canonical)
}

/// Explain only an updater-deleted override; never fall back silently.
pub fn stale_override_message(path: &Path) -> Option<String> {
    if fs::symlink_metadata(path).err()?.kind() != std::io::ErrorKind::NotFound
        || !path.file_name()?.to_str()?.starts_with("muse-bin-")
    {
        return None;
    }
    let launcher = path.parent()?.join("muse");
    let current = resolve_binary(&launcher).ok()?;
    // An unrecognized or absent launcher resolves to itself, not a native child.
    if current == launcher.canonicalize().ok()? || !fs::metadata(&current).ok()?.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(&current).ok()?.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(format!("RHAND_MUSE_BIN points to {}, which no longer exists (Muse updates remove old versions). The current Muse is {}. Unset RHAND_MUSE_BIN (rhand finds the current Muse itself) or set it to the launcher {}.", path.display(), current.display(), launcher.display()))
}

/// Withdrawal identifies the canonical directory without following an unsafe native
/// symlink or requiring a launcher-selected release that an updater already removed.
pub fn resolve_removal_binary(path: &Path) -> Result<PathBuf, RhandError> {
    if path
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.starts_with("muse-bin-"))
    {
        let directory = install_directory(path)?;
        return Ok(directory.join(path.file_name().expect("checked filename")));
    }
    let launcher = path.canonicalize()?;
    let mut prefix = String::new();
    fs::File::open(&launcher)?
        .take(65_536)
        .read_to_string(&mut prefix)?;
    if launcher_selection(&prefix)?.is_some() {
        return Ok(launcher
            .parent()
            .expect("absolute launcher")
            .join("muse-bin-removal"));
    }
    Err(RhandError::Config("Removal needs an absolute muse-bin-<version> path (it may be missing), or the verified Muse launcher".into()))
}

pub fn disabled(req: &RunRequest) -> bool {
    req.disable_sandbox
        || req.perms == Perms::Yolo
        || req
            .extra_args
            .iter()
            .any(|a| matches!(a.as_str(), "--disable-sandbox" | "--yolo"))
}

fn failure_message(binary: &Path, note: &str, apparmor_restricted: bool) -> String {
    if apparmor_restricted {
        format!("Muse is blocked by this host's AppArmor restriction ({}). Run once: rhand setup muse (or pass --disable-sandbox to run without Muse's sandbox; this choice is recorded).", binary.display())
    } else {
        format!("Muse sandbox preflight failed for {} before a model launch. {note} To deliberately run without Muse's sandbox, choose `--disable-sandbox` (preset: disable_sandbox = true); this explicit choice is recorded.", binary.display())
    }
}

pub fn probe(req: &RunRequest, binary: &Path) -> Result<Option<SandboxProbe>, RhandError> {
    if disabled(req) {
        return Ok(None);
    }
    let binary = resolve_binary(binary)?;
    let mut command = CommandSpec::default();
    let fix;
    let apparmor_restricted;
    if cfg!(target_os = "linux") {
        install_directory(&binary)?;
        command.program = binary.clone();
        command.args = [
            "__tbh_internal_bwrap",
            "--unshare-user",
            "--unshare-net",
            "--ro-bind",
            "/",
            "/",
            "/bin/true",
        ]
        .map(str::to_string)
        .to_vec();
        command
            .env_set
            .insert("TBH_INTERNAL_MODE".into(), "bwrap".into());
        let restriction = restriction().unwrap_or(None);
        fix = restriction_note(restriction);
        apparmor_restricted = restriction == Some(true);
    } else if cfg!(target_os = "macos") {
        if !Path::new("/usr/bin/sandbox-exec").is_file() {
            return Ok(None);
        }
        command.program = "/usr/bin/sandbox-exec".into();
        command.args = ["-p", "(version 1) (allow default)", "/usr/bin/true"]
            .map(str::to_string)
            .to_vec();
        fix = "Muse uses macOS Seatbelt; run `rhand setup muse` to check sandbox-exec availability. This local check does not verify Muse's full native policy.";
        apparmor_restricted = false;
    } else {
        return Ok(None);
    }
    let mut failure = Failure::new(
        FailureClass::InvalidRequest,
        failure_message(&binary, fix, apparmor_restricted),
        "sandbox_preflight",
    );
    failure.native_code = Some("sandbox_unavailable".into());
    Ok(Some(SandboxProbe {
        command,
        failure,
        verifies_sandbox: !cfg!(target_os = "macos"),
    }))
}

pub fn restriction_note(restriction: Option<bool>) -> &'static str {
    match restriction {
        Some(true) => "Muse is blocked by this host's AppArmor restriction. Run once: rhand setup muse",
        Some(false) => "AppArmor's unprivileged-userns restriction is disabled. No AppArmor repair is proposed; inspect Muse's selected helper and other host sandbox restrictions if the probe fails.",
        None => "The AppArmor user-namespace restriction could not be established. Setup will not guess a repair. Check the kernel/sysctl availability and Muse's sandbox diagnostics.",
    }
}

/// None means the kernel restriction could not be established, not that it is off.
pub fn restriction() -> Result<Option<bool>, std::io::Error> {
    match fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns") {
        Ok(text) => match text.trim() {
            "1" => Ok(Some(true)),
            "0" => Ok(Some(false)),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unexpected AppArmor restriction value",
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn literal_path(path: &Path) -> Result<&str, RhandError> {
    path.to_str().filter(|s| path.is_absolute() && !s.chars().any(|c| c.is_control() || "\\\"*?[]{}^".contains(c)))
        .ok_or_else(|| RhandError::Config("Muse path must be absolute without AppArmor metacharacters, quotes, backslashes or control characters".into()))
}

/// Validate caller components before appending the implementation-owned wildcard.
/// The binary may be absent so a grant remains removable after an update.
pub fn install_directory(binary: &Path) -> Result<PathBuf, RhandError> {
    literal_path(binary)?;
    let suffix = binary
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("muse-bin-"))
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        });
    if suffix.is_none() {
        return Err(RhandError::Config("setup/admission requires a direct native Muse executable named muse-bin-<version> with 1..128 ASCII letters, digits, '.', '_' or '-'; never bwrap or another helper".into()));
    }
    let parent = binary
        .parent()
        .ok_or_else(|| RhandError::Config("Muse binary has no parent directory".into()))?;
    let directory = parent.canonicalize()?;
    literal_path(&directory)?;
    if !directory.is_dir()
        || binary.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err(RhandError::Config(
            "Muse native binary must be a direct child of its canonical installation directory"
                .into(),
        ));
    }
    Ok(directory)
}

pub fn profile(binary: &Path) -> Result<(PathBuf, String), RhandError> {
    let directory = install_directory(binary)?;
    let attachment = directory.join("muse-bin-*").display().to_string();
    let name = format!(
        "rhand-muse-pattern-{:x}",
        Sha256::digest(attachment.as_bytes())
    );
    let text = format!("# Managed by rhand setup muse; canonical Muse directory/prefix grant.\nabi <abi/4.0>,\ninclude <tunables/global>\nprofile {name} \"{attachment}\" flags=(unconfined) {{\n  userns,\n}}\n");
    Ok((PathBuf::from("/etc/apparmor.d").join(name), text))
}

/// Exact old bytes/identity are retained only for explicit legacy removal plans.
pub fn legacy_profile(binary: &Path) -> Result<(PathBuf, String), RhandError> {
    let path = literal_path(binary)?;
    if !binary
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.starts_with("muse-bin-"))
    {
        return Err(RhandError::Config("Not a legacy native Muse path".into()));
    }
    let name = format!("rhand-muse-{:x}", Sha256::digest(path.as_bytes()));
    let text = format!("# Managed by rhand setup muse; exact native Muse executable only.\nabi <abi/4.0>,\ninclude <tunables/global>\nprofile {name} \"{path}\" flags=(unconfined) {{\n  userns,\n}}\n");
    Ok((PathBuf::from("/etc/apparmor.d").join(name), text))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Selector excerpt from the installed launcher v4 (Muse 1.4.23-R8977.1).
    const V4_LAUNCHER: &str = r#"#!/bin/bash
launcher_version="4"
version_pattern='^[0-9]+\.[0-9]+\.[0-9]+-R[0-9]+(\.[0-9]+)?$'
active_binary() {
  local dir="$1"
  local version
  version=""
  [[ ! -r "$dir/.muse-version" ]] || version="$(<"$dir/.muse-version")"
  [[ "$version" =~ $version_pattern ]] || return 1
  printf '%s/muse-bin-%s\n' "$dir" "$version"
}
"#;

    #[test]
    fn v4_selection_pins_across_launcher_versions_and_allows_removal() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().canonicalize().unwrap();
        let launcher = directory.join("muse");
        for release in ["1.4.23-R8977.1", "1.4.23-R8977"] {
            let native = directory.join(format!("muse-bin-{release}"));
            fs::write(&native, b"native").unwrap();
            fs::write(directory.join(".muse-version"), format!("{release}\n")).unwrap();
            for version in ["4", "5"] {
                let script = V4_LAUNCHER
                    .replace("\"4\"", &format!("\"{version}\""))
                    .replace("  local dir=\"$1\"", "\tlocal dir=\"$1\"  ");
                fs::write(&launcher, script).unwrap();
                assert_eq!(resolve_binary(&launcher).unwrap(), native);
            }
        }
        fs::write(directory.join(".muse-version"), "1.4.24-R9000\n").unwrap();
        assert!(resolve_binary(&launcher).is_err());
        assert_eq!(
            resolve_removal_binary(&launcher).unwrap(),
            directory.join("muse-bin-removal")
        );
    }

    #[test]
    fn changed_or_missing_selector_refuses_with_launcher_version() {
        let root = tempfile::tempdir().unwrap();
        let launcher = root.path().join("muse");
        for script in [
            V4_LAUNCHER.replace("muse-bin-%s", "different-%s"),
            V4_LAUNCHER.replace("active_binary()", "not_active_binary()"),
        ] {
            fs::write(&launcher, script).unwrap();
            for error in [
                resolve_binary(&launcher).unwrap_err(),
                resolve_removal_binary(&launcher).unwrap_err(),
            ] {
                let message = error.to_string();
                assert!(message.contains("unrecognized Muse launcher"), "{message}");
                assert!(message.contains("version \"4\""), "{message}");
            }
        }
    }

    #[test]
    fn v4_selector_rejects_versions_outside_its_release_pattern() {
        let root = tempfile::tempdir().unwrap();
        let launcher = root.path().join("muse");
        fs::write(&launcher, V4_LAUNCHER).unwrap();
        for release in [
            "1.4.23",
            "1.4.23-R8977.1.2",
            "1.4.23-R8977_1",
            "1.4.23-R",
            "1.4.23-R8977.1 ",
        ] {
            let native = root.path().join(format!("muse-bin-{}", release.trim()));
            fs::write(&native, b"native").unwrap();
            fs::write(root.path().join(".muse-version"), format!("{release}\n")).unwrap();
            let message = resolve_binary(&launcher).unwrap_err().to_string();
            assert!(message.contains(".muse-version is invalid"), "{message}");
        }
    }
    #[test]
    fn refusal_keeps_path_and_opt_out_for_each_restriction_state_and_seatbelt() {
        let binary = Path::new("/opt/muse-bin-v");
        assert_eq!(failure_message(binary, restriction_note(Some(true)), true), "Muse is blocked by this host's AppArmor restriction (/opt/muse-bin-v). Run once: rhand setup muse (or pass --disable-sandbox to run without Muse's sandbox; this choice is recorded).");
        for note in [
            restriction_note(Some(false)),
            restriction_note(None),
            "Muse uses macOS Seatbelt",
        ] {
            let message = failure_message(binary, note, false);
            assert!(message.contains("/opt/muse-bin-v"));
            assert!(message.contains(note));
            assert!(message.contains("--disable-sandbox"));
            assert!(message.contains("this explicit choice is recorded"));
            assert!(!message.starts_with("Muse is blocked by this host's AppArmor restriction ("));
        }
    }

    #[test]
    #[cfg(unix)]
    fn stale_override_hint_requires_a_missing_version_and_a_working_selection() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("muse-bin-old");
        let launcher = root.path().join("muse");
        let current = root.path().join("muse-bin-new");
        assert!(stale_override_message(&missing).is_none());
        // Selection is read-only; these files must never be executed.
        fs::write(
            &launcher,
            "#!/bin/sh\nlauncher_version=\"3\"\nactive_binary() { :; }\n",
        )
        .unwrap();
        fs::write(root.path().join(".muse-version"), "new\n").unwrap();
        assert!(stale_override_message(&missing).is_none());
        fs::write(&current, "").unwrap();
        fs::set_permissions(&current, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(stale_override_message(&missing).is_none());
        fs::set_permissions(&current, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(stale_override_message(&missing)
            .unwrap()
            .contains(&format!("The current Muse is {}", current.display())));
        assert!(stale_override_message(&current).is_none());
        assert!(stale_override_message(&root.path().join("other")).is_none());
        symlink(
            root.path().join("absent"),
            root.path().join("muse-bin-link"),
        )
        .unwrap();
        assert!(stale_override_message(&root.path().join("muse-bin-link")).is_none());
        fs::write(root.path().join(".muse-version"), "../outside").unwrap();
        assert!(stale_override_message(&missing).is_none());
        fs::write(&launcher, "#!/bin/sh\n# unrecognized launcher\n").unwrap();
        assert!(stale_override_message(&missing).is_none());

        fs::write(&launcher, V4_LAUNCHER).unwrap();
        let current_v4 = root.path().join("muse-bin-1.4.23-R8977.1");
        fs::rename(&current, &current_v4).unwrap();
        fs::write(root.path().join(".muse-version"), "1.4.23-R8977.1\n").unwrap();
        assert!(stale_override_message(&missing)
            .unwrap()
            .contains(&format!("The current Muse is {}", current_v4.display())));
    }

    #[test]
    fn restriction_diagnostics_distinguish_enabled_disabled_and_unknown() {
        assert!(restriction_note(Some(true)).contains("rhand setup muse"));
        assert!(restriction_note(Some(false)).contains("disabled"));
        assert!(restriction_note(None).contains("could not be established"));
        assert!(restriction_note(None).contains("will not guess a repair"));
    }
    #[test]
    fn profile_is_stable_across_versions_and_has_one_literal_directory_pattern() {
        let (path, text) = profile(Path::new("/opt/muse-bin-1.4.14")).unwrap();
        assert_eq!(path.parent().unwrap(), Path::new("/etc/apparmor.d"));
        assert!(path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("rhand-muse-"));
        assert!(text.contains("\"/opt/muse-bin-*\" flags=(unconfined)"));
        assert_eq!(
            (path, text),
            profile(Path::new("/opt/muse-bin-1.4.15")).unwrap()
        );
        for bad in [
            "/opt/muse-bin-",
            "/opt/muse-bin-a b",
            "/opt/muse-bin-é",
            "/opt/muse-bin-*",
            "/opt/muse-bin-?",
            "/opt/muse-bin-a\nb",
            "/opt/muse-bin-{x}",
            "/opt/muse-bin-x\\x",
            "/opt/a*/muse-bin-valid",
            "/opt/a\"/muse-bin-valid",
            "/usr/bin/bwrap",
            "/bin/sh",
        ] {
            assert!(profile(Path::new(bad)).is_err());
        }
    }
    #[test]
    fn resolves_launcher_state_and_symlinks_without_executing_it() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = dir.path().join("muse");
        fs::write(
            &launcher,
            "#!/bin/sh\nlauncher_version=\"3\"\nactive_binary() {\nexit 99\n",
        )
        .unwrap();
        fs::write(dir.path().join(".muse-version"), "1.4.14\n").unwrap();
        let native = dir.path().join("muse-bin-1.4.14");
        fs::write(&native, b"native").unwrap();
        let link = dir.path().join("native-link");
        std::os::unix::fs::symlink(&native, &link).unwrap();
        assert_eq!(
            resolve_binary(&link).unwrap(),
            native.canonicalize().unwrap()
        );
        assert_eq!(
            resolve_binary(&launcher).unwrap(),
            native.canonicalize().unwrap()
        );
        fs::write(dir.path().join(".muse-version"), "../../other").unwrap();
        assert!(resolve_binary(&launcher).is_err());
    }
    #[test]
    fn release_suffix_is_bounded_and_launcher_cannot_select_symlink_outside() {
        assert!(profile(&PathBuf::from(format!("/opt/muse-bin-{}", "a".repeat(129)))).is_err());
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("bin");
        fs::create_dir(&directory).unwrap();
        let launcher = directory.join("muse");
        fs::write(&launcher, V4_LAUNCHER).unwrap();
        fs::write(directory.join(".muse-version"), "1.4.23-R8977.1").unwrap();
        let outside = root.path().join("muse-bin-outside");
        fs::write(&outside, "native").unwrap();
        std::os::unix::fs::symlink(&outside, directory.join("muse-bin-1.4.23-R8977.1")).unwrap();
        assert!(resolve_binary(&launcher).is_err());
        // Withdrawal does not follow that link or need any selected version.
        assert_eq!(
            resolve_removal_binary(&launcher).unwrap(),
            directory.join("muse-bin-removal")
        );
        assert_eq!(
            resolve_removal_binary(&directory.join("muse-bin-missing")).unwrap(),
            directory.join("muse-bin-missing")
        );
    }
}
