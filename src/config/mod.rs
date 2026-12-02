use anyhow::{Context, Result, bail};
use std::env;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use crate::paths::paths;

/// Resolve the editor command string from `VISUAL`, `EDITOR`, or fallback `"vim"`.
fn resolve_editor_command(visual: Option<&str>, editor: Option<&str>) -> String {
    if let Some(v) = visual
        && !v.trim().is_empty()
    {
        return v.to_string();
    }
    if let Some(e) = editor
        && !e.trim().is_empty()
    {
        return e.to_string();
    }
    "vim".to_string()
}

/// Split an editor command string into program and arguments using POSIX-like quoting rules.
fn split_command_line(input: &str) -> Result<Vec<String>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        SingleQuote,
        DoubleQuote,
    }

    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut state = State::Normal;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match state {
            State::Normal => match ch {
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\'' => {
                    in_token = true;
                    state = State::SingleQuote;
                }
                '"' => {
                    in_token = true;
                    state = State::DoubleQuote;
                }
                '\\' => {
                    in_token = true;
                    match chars.next() {
                        Some(escaped) => current.push(escaped),
                        None => bail!("trailing backslash in editor command: {:?}", input),
                    }
                }
                c => {
                    in_token = true;
                    current.push(c);
                }
            },
            State::SingleQuote => {
                if ch == '\'' {
                    state = State::Normal;
                } else {
                    current.push(ch);
                }
            }
            State::DoubleQuote => match ch {
                '"' => state = State::Normal,
                '\\' => match chars.next() {
                    Some(escaped @ ('"' | '\\' | '$' | '`')) => current.push(escaped),
                    Some(other) => {
                        current.push('\\');
                        current.push(other);
                    }
                    None => bail!("unterminated escape in editor command: {:?}", input),
                },
                c => current.push(c),
            },
        }
    }

    if state != State::Normal {
        bail!("unterminated quote in editor command: {:?}", input);
    }
    if in_token {
        args.push(current);
    }

    Ok(args)
}

/// Build the editor executable and argument list for opening `config_path`.
fn build_editor_command(editor_cmd: &str, config_path: &Path) -> Result<(String, Vec<OsString>)> {
    let mut parts = split_command_line(editor_cmd)?;
    if parts.is_empty() {
        bail!("editor command is empty");
    }

    let program = parts.remove(0);
    let mut args: Vec<OsString> = parts.into_iter().map(OsString::from).collect();

    // If the editor is vim (case-insensitive check on the binary name), add -n to avoid swap files
    let is_vim = Path::new(&program)
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase().contains("vim"))
        .unwrap_or(false);

    if is_vim && !args.iter().any(|a| a == "-n") {
        args.push(OsString::from("-n"));
    }

    args.push(config_path.as_os_str().to_os_string());
    Ok((program, args))
}

pub fn cmd_config() -> Result<()> {
    let p = paths()?;
    let config_path = p.config;
    if config_path.is_dir() {
        bail!(
            "config path is a directory, expected a config file (check RZ_CONFIG): {}",
            config_path.display()
        );
    }

    // Determine editor:
    // 1. VISUAL env var
    // 2. EDITOR env var
    // 3. default "vim"
    let editor_cmd = resolve_editor_command(
        env::var("VISUAL").ok().as_deref(),
        env::var("EDITOR").ok().as_deref(),
    );
    let (program, args) = build_editor_command(&editor_cmd, &config_path)?;

    let mut cmd = Command::new(&program);
    cmd.args(&args);

    // Replace current process with editor
    let err = cmd.exec();
    Err(err).context(format!("failed to launch editor: {}", editor_cmd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn resolve_editor_prefers_visual_then_editor_then_vim() {
        assert_eq!(
            resolve_editor_command(Some("code --wait"), Some("nano")),
            "code --wait"
        );
        assert_eq!(resolve_editor_command(Some("   "), Some("nano")), "nano");
        assert_eq!(resolve_editor_command(None, Some("nvim")), "nvim");
        assert_eq!(resolve_editor_command(None, Some("")), "vim");
        assert_eq!(resolve_editor_command(None, None), "vim");
    }

    #[test]
    fn split_command_line_handles_args_quotes_and_escapes() {
        assert_eq!(
            split_command_line("code --wait").unwrap(),
            vec!["code", "--wait"]
        );
        assert_eq!(
            split_command_line(
                "'/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code' --wait"
            )
            .unwrap(),
            vec![
                "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
                "--wait"
            ]
        );
        assert_eq!(
            split_command_line(r#""/path/with spaces/editor" --opt="a b""#).unwrap(),
            vec!["/path/with spaces/editor", "--opt=a b"]
        );
        assert_eq!(
            split_command_line(r"my\ editor --flag").unwrap(),
            vec!["my editor", "--flag"]
        );
        assert!(split_command_line("code \"--wait").is_err());
        assert!(split_command_line("code '--wait").is_err());
        assert!(split_command_line("code \\").is_err());
    }

    #[test]
    fn build_editor_command_splits_args_and_handles_vim_flag() {
        let cfg = PathBuf::from("/home/user/.rz/config.toml");

        let (prog, args) = build_editor_command("code --wait", &cfg).unwrap();
        assert_eq!(prog, "code");
        assert_eq!(args, vec![OsString::from("--wait"), OsString::from(&cfg)]);

        let (prog, args) = build_editor_command("/opt/homebrew/bin/nvim -u NONE", &cfg).unwrap();
        assert_eq!(prog, "/opt/homebrew/bin/nvim");
        assert_eq!(
            args,
            vec![
                OsString::from("-u"),
                OsString::from("NONE"),
                OsString::from("-n"),
                OsString::from(&cfg)
            ]
        );

        // Does not duplicate -n when already present
        let (prog, args) = build_editor_command("vim -n", &cfg).unwrap();
        assert_eq!(prog, "vim");
        assert_eq!(args, vec![OsString::from("-n"), OsString::from(&cfg)]);
    }
}
