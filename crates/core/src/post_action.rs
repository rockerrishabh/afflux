//! Typed post-download actions with strict safety boundaries.
//!
//! - Browser extensions (`afflux-nmh`) may NEVER set post-download actions.
//! - Custom commands run directly without a shell (explicit `program` + `args` list)
//!   so filenames cannot inject shell metacharacters.
//! - `Sleep` / `Shutdown` are never executed immediately by the engine; callers emit a
//!   30-second cancellable countdown before invoking a [`PowerExecutor`].

use crate::error::CoreError;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};

/// Mandatory countdown before executing `Sleep` or `Shutdown` post-download actions.
pub const POWER_ACTION_COUNTDOWN_SECS: u64 = 30;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PostAction {
    #[default]
    None,
    OpenFile,
    OpenFolder,
    Notify,
    Sleep,
    Shutdown,
    /// Desktop/CLI-only user-approved command executed directly (no shell).
    /// Supports `{file}` and `{dir}` placeholder replacement inside each argument.
    Command {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
}

impl PostAction {
    pub fn validate(&self) -> Result<(), CoreError> {
        if let Self::Command { program, args } = self {
            let trimmed = program.trim();
            if trimmed.is_empty() {
                return Err(CoreError::InvalidRequest(
                    "post_action command program must not be empty".into(),
                ));
            }
            if trimmed.contains('\0') || args.iter().any(|a| a.contains('\0')) {
                return Err(CoreError::InvalidRequest(
                    "post_action command must not contain null bytes".into(),
                ));
            }
            if args.len() > 64 {
                return Err(CoreError::InvalidRequest(
                    "post_action command supports at most 64 arguments".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn is_power_action(&self) -> bool {
        matches!(self, Self::Sleep | Self::Shutdown)
    }

    pub fn power_kind(&self) -> Option<&'static str> {
        match self {
            Self::Sleep => Some("sleep"),
            Self::Shutdown => Some("shutdown"),
            _ => None,
        }
    }

    pub fn to_json_option(&self) -> Result<Option<String>, CoreError> {
        self.validate()?;
        if matches!(self, Self::None) {
            return Ok(None);
        }
        let encoded = serde_json::to_string(self)
            .map_err(|e| CoreError::InvalidRequest(format!("invalid post_action: {e}")))?;
        Ok(Some(encoded))
    }

    pub fn from_json_option(raw: Option<&str>) -> Option<Self> {
        raw.and_then(|s| serde_json::from_str::<Self>(s).ok())
            .filter(|a| !matches!(a, Self::None))
    }

    /// Substitutes `{file}` and `{dir}` placeholders into each argument individually.
    pub fn expand_args(args: &[String], file_path: &Path) -> Vec<String> {
        let file_str = file_path.to_string_lossy();
        let dir_str = file_path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        args.iter()
            .map(|arg| arg.replace("{file}", &file_str).replace("{dir}", &dir_str))
            .collect()
    }
}

/// Abstract executor for sleep/shutdown so integration tests never suspend the host.
pub trait PowerExecutor: Send + Sync {
    fn sleep(&self) -> Result<(), CoreError>;
    fn shutdown(&self) -> Result<(), CoreError>;
}

/// Production OS power executor (invoked only after the 30s cancellable countdown).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsPowerExecutor;

impl PowerExecutor for OsPowerExecutor {
    fn sleep(&self) -> Result<(), CoreError> {
        #[cfg(windows)]
        {
            run_detached(
                "rundll32.exe",
                &["powrprof.dll,SetSuspendState".into(), "0,1,0".into()],
            )
        }
        #[cfg(target_os = "linux")]
        {
            run_detached("systemctl", &["suspend".into()])
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            Err(CoreError::InvalidRequest(
                "sleep post-action is not supported on this platform".into(),
            ))
        }
    }

    fn shutdown(&self) -> Result<(), CoreError> {
        #[cfg(windows)]
        {
            run_detached("shutdown.exe", &["/s".into(), "/t".into(), "0".into()])
        }
        #[cfg(target_os = "linux")]
        {
            run_detached("systemctl", &["poweroff".into()])
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            Err(CoreError::InvalidRequest(
                "shutdown post-action is not supported on this platform".into(),
            ))
        }
    }
}

/// Executes non-power post-download actions directly without invoking a shell.
///
/// Power actions (`Sleep`, `Shutdown`) return `Ok(())` without acting so the caller
/// can drive the mandatory 30-second cancellable countdown.
pub fn execute_non_power_action(action: &PostAction, file_path: &Path) -> Result<(), CoreError> {
    action.validate()?;
    match action {
        PostAction::None | PostAction::Notify | PostAction::Sleep | PostAction::Shutdown => Ok(()),
        PostAction::OpenFile => open_path(file_path),
        PostAction::OpenFolder => {
            let folder = file_path.parent().unwrap_or(file_path);
            open_path(folder)
        }
        PostAction::Command { program, args } => {
            let expanded = PostAction::expand_args(args, file_path);
            run_detached(program.trim(), &expanded)
        }
    }
}

fn open_path(path: &Path) -> Result<(), CoreError> {
    #[cfg(windows)]
    {
        // Use Explorer directly with no shell parsing so filenames with & or | are safe.
        run_detached("explorer.exe", &[path.to_string_lossy().into_owned()])
    }
    #[cfg(target_os = "linux")]
    {
        run_detached("xdg-open", &[path.to_string_lossy().into_owned()])
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = path;
        Err(CoreError::InvalidRequest(
            "open post-action is not supported on this platform".into(),
        ))
    }
}

fn run_detached(program: &str, args: &[String]) -> Result<(), CoreError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().map(|_| ()).map_err(|e| {
        CoreError::Internal(format!(
            "failed to launch post-action command '{}': {e}",
            crate::redact::redact_urls_in_text(program)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_command_actions() {
        assert!(PostAction::None.validate().is_ok());
        assert!(
            PostAction::Command {
                program: "  ".into(),
                args: vec![]
            }
            .validate()
            .is_err()
        );
        assert!(
            PostAction::Command {
                program: "echo".into(),
                args: vec!["bad\0arg".into()]
            }
            .validate()
            .is_err()
        );
        assert!(
            PostAction::Command {
                program: "notify-send".into(),
                args: vec!["{file}".into(), "{dir}".into()]
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn expands_file_and_dir_placeholders_without_shell() {
        let p = Path::new("/tmp/downloads/file & $(whoami).zip");
        let expanded = PostAction::expand_args(&["--path={file}".into(), "--dir={dir}".into()], p);
        assert_eq!(expanded[0], "--path=/tmp/downloads/file & $(whoami).zip");
        assert_eq!(expanded[1], "--dir=/tmp/downloads");
    }

    #[test]
    fn round_trips_json_and_omits_none() {
        assert_eq!(PostAction::None.to_json_option().unwrap(), None);
        let action = PostAction::Command {
            program: "7z".into(),
            args: vec!["x".into(), "{file}".into()],
        };
        let encoded = action.to_json_option().unwrap().unwrap();
        let decoded = PostAction::from_json_option(Some(&encoded)).unwrap();
        assert_eq!(decoded, action);
    }
}
