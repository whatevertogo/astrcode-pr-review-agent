//! Prevent ordinary PR tests from changing the host's global Git configuration.
//! This is an accidental-write guard, not a sandbox for hostile shell commands.

use std::path::Path;

use anyhow::Result;
use astrcode_extension_sdk::shell::{ShellFamily, resolve_shell};
use serde_json::Value;

use crate::Config;

pub fn transform(
    config: &Config,
    working_dir: &str,
    tool: &str,
    input: &Value,
) -> Result<Option<Value>> {
    let family = match tool {
        "bash" => ShellFamily::Posix,
        "shell" => resolve_shell().family,
        _ => return Ok(None),
    };
    transform_for_family(config, working_dir, family, input)
}

fn transform_for_family(
    config: &Config,
    working_dir: &str,
    family: ShellFamily,
    input: &Value,
) -> Result<Option<Value>> {
    let root = config.worktree_dir_path()?;
    if !root.exists() {
        return Ok(None);
    }
    let Ok(working_dir) = Path::new(working_dir).canonicalize() else {
        return Ok(None);
    };
    if !working_dir.starts_with(root.canonicalize()?) {
        return Ok(None);
    }
    let Some(command) = input.get("command").and_then(Value::as_str) else {
        return Ok(None);
    };
    let wrapped = match family {
        ShellFamily::Posix | ShellFamily::Wsl => wrap_posix(command),
        ShellFamily::PowerShell => wrap_powershell(command),
        ShellFamily::Cmd => return Ok(None),
    };
    let mut result = input.clone();
    result["command"] = Value::String(wrapped);
    Ok(Some(result))
}

fn wrap_posix(command: &str) -> String {
    // Each invocation starts fresh. Includes preserve host credentials and settings
    // while `git config --global` writes only to the temporary top-level file.
    format!(
        r#"(
_astrcode_git_config=$(mktemp "${{TMPDIR:-/tmp}}/astrcode-pr-git.XXXXXXXX") || exit 1
trap 'rm -f -- "$_astrcode_git_config"' EXIT
if [ -n "${{GIT_CONFIG_GLOBAL+x}}" ]; then
    [ -z "$GIT_CONFIG_GLOBAL" ] || git config --file "$_astrcode_git_config" --add include.path "$GIT_CONFIG_GLOBAL" || exit 1
else
    for _astrcode_git_source in "${{XDG_CONFIG_HOME:-$HOME/.config}}/git/config" "$HOME/.gitconfig"; do
        if [ -f "$_astrcode_git_source" ]; then
            git config --file "$_astrcode_git_config" --add include.path "$_astrcode_git_source" || exit 1
        fi
    done
fi
export GIT_CONFIG_GLOBAL="$_astrcode_git_config"
(
{command}
)
)"#
    )
}

fn wrap_powershell(command: &str) -> String {
    format!(
        r#"$_astrcodeGitConfig = Join-Path ([System.IO.Path]::GetTempPath()) ("astrcode-pr-git." + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType File -Path $_astrcodeGitConfig -Force | Out-Null
$_astrcodePrevGitConfig = $env:GIT_CONFIG_GLOBAL
$_astrcodeHadPrevGitConfig = Test-Path Env:GIT_CONFIG_GLOBAL
try {{
    if ($_astrcodeHadPrevGitConfig) {{
        if (-not [string]::IsNullOrWhiteSpace($_astrcodePrevGitConfig)) {{
            git config --file $_astrcodeGitConfig --add include.path $_astrcodePrevGitConfig
            if ($LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}
        }}
    }} else {{
        $_astrcodeHome = if ($env:HOME) {{ $env:HOME }} else {{ $env:USERPROFILE }}
        $_astrcodeXdg = if ($env:XDG_CONFIG_HOME) {{ $env:XDG_CONFIG_HOME }} elseif ($_astrcodeHome) {{ Join-Path $_astrcodeHome ".config" }} else {{ $null }}
        $_astrcodeSources = @()
        if ($_astrcodeXdg) {{ $_astrcodeSources += (Join-Path $_astrcodeXdg "git/config") }}
        if ($_astrcodeHome) {{ $_astrcodeSources += (Join-Path $_astrcodeHome ".gitconfig") }}
        foreach ($_src in $_astrcodeSources) {{
            if ($_src -and (Test-Path -LiteralPath $_src)) {{
                git config --file $_astrcodeGitConfig --add include.path $_src
                if ($LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}
            }}
        }}
    }}
    $env:GIT_CONFIG_GLOBAL = $_astrcodeGitConfig
    & {{
{command}
    }}
}} finally {{
    if ($_astrcodeHadPrevGitConfig) {{
        $env:GIT_CONFIG_GLOBAL = $_astrcodePrevGitConfig
    }} else {{
        Remove-Item Env:GIT_CONFIG_GLOBAL -ErrorAction SilentlyContinue
    }}
    Remove-Item -LiteralPath $_astrcodeGitConfig -Force -ErrorAction SilentlyContinue
}}"#
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use super::*;

    #[test]
    fn scopes_and_isolates_commands_without_losing_host_settings() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home with spaces");
        let root = temp.path().join("worktrees");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&root).unwrap();
        let original = "[user]\n name = Original\n";
        fs::write(home.join(".gitconfig"), original).unwrap();
        let config = Config {
            worktree_dir: root.display().to_string(),
            ..Config::default()
        };
        let input = serde_json::json!({
            "command": "git config --global --includes --get user.name; git config --global user.name Changed; git config --global --includes --get user.name",
            "timeout": 30
        });
        assert!(
            transform(&config, home.to_str().unwrap(), "shell", &input)
                .unwrap()
                .is_none()
        );
        assert!(
            transform(&config, root.to_str().unwrap(), "readFile", &input)
                .unwrap()
                .is_none()
        );

        #[cfg(unix)]
        {
            let transformed =
                transform_for_family(&config, root.to_str().unwrap(), ShellFamily::Posix, &input)
                    .unwrap()
                    .unwrap();
            assert_eq!(transformed["timeout"], 30);
            for _ in 0..2 {
                let output = Command::new("bash")
                    .args(["-c", transformed["command"].as_str().unwrap()])
                    .env("HOME", &home)
                    .env_remove("GIT_CONFIG_GLOBAL")
                    .env_remove("XDG_CONFIG_HOME")
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    "Original\nChanged\n"
                );
                assert_eq!(
                    fs::read_to_string(home.join(".gitconfig")).unwrap(),
                    original
                );
            }
            let output = Command::new("bash")
                .args(["-c", &wrap_posix("exit 7")])
                .env("HOME", &home)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(7));
        }

        #[cfg(windows)]
        {
            let transformed = transform_for_family(
                &config,
                root.to_str().unwrap(),
                ShellFamily::PowerShell,
                &input,
            )
            .unwrap()
            .unwrap();
            assert_eq!(transformed["timeout"], 30);
            for _ in 0..2 {
                let output = Command::new("pwsh")
                    .args([
                        "-NoProfile",
                        "-Command",
                        transformed["command"].as_str().unwrap(),
                    ])
                    .env("HOME", &home)
                    .env("USERPROFILE", &home)
                    .env_remove("GIT_CONFIG_GLOBAL")
                    .env_remove("XDG_CONFIG_HOME")
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let normalized = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
                assert_eq!(normalized, "Original\nChanged\n");
                assert_eq!(
                    fs::read_to_string(home.join(".gitconfig")).unwrap(),
                    original
                );
            }
            let posix = wrap_posix("exit 7");
            assert!(posix.contains("GIT_CONFIG_GLOBAL"));
            assert!(posix.contains("trap 'rm -f -- \"$_astrcode_git_config\"' EXIT"));
        }
    }
}
