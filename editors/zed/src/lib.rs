#![forbid(unsafe_code)]

use zed_extension_api as zed;

struct Mo;

impl zed::Extension for Mo {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        _server: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<zed::Command> {
        let command = worktree
            .which("mo")
            .ok_or_else(|| "Install mo and add it to PATH".to_string())?;
        Ok(zed::Command {
            command,
            args: vec!["lsp".into()],
            env: worktree.shell_env(),
        })
    }
}

zed::register_extension!(Mo);
