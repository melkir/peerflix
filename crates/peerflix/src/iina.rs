//! Opening a stream in IINA.

use std::path::PathBuf;

use anyhow::{Context, bail};

use crate::{torrent::Stream, util::terminate};

/// An IINA of its own, which closes when this is dropped: iina-cli kept
/// running quits with it, and a SIGTERM to iina-cli closes it too.
pub struct Iina(tokio::process::Child);

impl Iina {
    /// Opens the stream's video in a new IINA, with its subtitles.
    pub fn open(stream: &Stream) -> anyhow::Result<Self> {
        let on_path = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|d| d.join("iina"))
                .find(|p| p.is_file())
        });
        let app = PathBuf::from("/Applications/IINA.app/Contents/MacOS/iina-cli");
        let bin = on_path
            .or_else(|| app.is_file().then_some(app))
            .context("IINA not found; install it with `brew install --cask iina`")?;
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(["--no-stdin", "--keep-running"]);
        if !stream.subtitles.is_empty() {
            cmd.arg(format!(
                "--mpv-sub-files={}",
                mpv_path_list(&stream.subtitles)
            ));
        }
        Ok(Self(cmd.arg(&stream.url).spawn().context("running IINA")?))
    }

    /// Returns once the player quits.
    pub async fn wait(&mut self) -> anyhow::Result<()> {
        let status = self.0.wait().await.context("running IINA")?;
        if !status.success() {
            bail!("IINA {status}");
        }
        Ok(())
    }
}

impl Drop for Iina {
    fn drop(&mut self) {
        terminate(self.0.id());
    }
}

/// Joins paths into an mpv path list, colon separated, with a backslash
/// escaping a colon or backslash within a path.
fn mpv_path_list(paths: &[String]) -> String {
    let escaped: Vec<_> = paths
        .iter()
        .map(|p| p.replace('\\', r"\\").replace(':', r"\:"))
        .collect();
    escaped.join(":")
}

#[cfg(test)]
mod tests {
    #[test]
    fn mpv_path_lists() {
        let urls = ["http://127.0.0.1:8888/a.srt".into(), r"b\c".into()];
        assert_eq!(
            super::mpv_path_list(&urls),
            r"http\://127.0.0.1\:8888/a.srt:b\\c"
        );
    }
}
