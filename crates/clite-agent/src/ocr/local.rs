//! Local OCR with Tesseract, when it is installed: no API, no cost, nothing leaves the machine.
//! It reads printed text well and handwriting or busy layouts poorly, and it cannot say what a
//! picture shows, so it stands behind an OCR model (see `mod.rs`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use once_cell::sync::Lazy;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// The installed languages per binary that runs.
static LANGUAGES: Lazy<Mutex<HashMap<String, Vec<String>>>> = Lazy::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, PartialEq)]
pub struct Tesseract {
    pub binary: String,
    /// `eng+ind`: the configured languages that are installed.
    pub languages: String,
}

impl Tesseract {
    /// The engine when the binary runs; the configured languages are narrowed to the installed
    /// ones (none of them installed: Tesseract's default).
    pub async fn detect(binary: &str, wanted: &str) -> Option<Tesseract> {
        let binary = if binary.trim().is_empty() { "tesseract" } else { binary.trim() };
        let cached = LANGUAGES.lock().unwrap().get(binary).cloned();
        let installed = match cached {
            Some(found) => found,
            // One that does not run is tried again the next time: it may be installed by then.
            None => {
                let found = list_languages(binary).await?;
                LANGUAGES.lock().unwrap().insert(binary.to_string(), found.clone());
                found
            }
        };
        Some(Tesseract { binary: binary.to_string(), languages: pick_languages(wanted, &installed) })
    }

    /// The cache tag: a different language set reads differently.
    pub fn tag(&self) -> String {
        format!("tesseract:{}", self.languages)
    }

    pub fn label(&self) -> String {
        if self.languages.is_empty() { "Tesseract".into() } else { format!("Tesseract ({})", self.languages) }
    }

    /// The text of one picture; an error when Tesseract failed or found nothing.
    pub async fn read(
        &self,
        image: &Path,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> anyhow::Result<String> {
        let mut command = Command::new(&self.binary);
        command.arg(image).arg("stdout");
        if !self.languages.is_empty() {
            command.arg("-l").arg(&self.languages);
        }
        // Several pages run side by side; Tesseract's own threads on top of that make every
        // run crawl (three at once went from under a second to a minute), so one thread each.
        command.env("OMP_THREAD_LIMIT", "1");
        command.stdin(std::process::Stdio::null()).kill_on_drop(true);
        let output = tokio::select! {
            out = tokio::time::timeout(timeout, command.output()) => out,
            _ = cancel.cancelled() => anyhow::bail!("interrupted"),
        };
        let output = match output {
            Err(_) => anyhow::bail!("Tesseract took longer than {}s", timeout.as_secs()),
            Ok(Err(e)) => anyhow::bail!("Tesseract did not run: {e}"),
            Ok(Ok(o)) => o,
        };
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("Tesseract failed: {}", err.lines().last().unwrap_or("").trim());
        }
        let text = clean(&String::from_utf8_lossy(&output.stdout));
        if text.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
            anyhow::bail!("Tesseract found no text");
        }
        Ok(text)
    }
}

async fn list_languages(binary: &str) -> Option<Vec<String>> {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(binary)
            .arg("--list-langs")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    // Older versions print the list on stderr.
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    Some(
        text.lines()
            .skip_while(|l| !l.to_ascii_lowercase().contains("languages"))
            .skip(1)
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.contains(' '))
            .map(str::to_string)
            .collect(),
    )
}

/// The wanted languages (`eng+ind`, `eng,ind` or a list) that are installed, joined by `+`.
pub fn pick_languages(wanted: &str, installed: &[String]) -> String {
    let picked: Vec<&str> = wanted
        .split(['+', ',', ' '])
        .map(str::trim)
        .filter(|l| !l.is_empty() && installed.iter().any(|i| i == l))
        .collect();
    picked.join("+")
}

/// Tesseract's output without its trailing form feeds and runs of blank lines.
fn clean(text: &str) -> String {
    let mut out = String::new();
    let mut blank = 0;
    for line in text.replace('\x0c', "").lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_are_narrowed_to_installed_ones() {
        let installed = vec!["eng".to_string(), "osd".to_string()];
        assert_eq!(pick_languages("eng+ind", &installed), "eng");
        assert_eq!(pick_languages("ind", &installed), "");
        assert_eq!(pick_languages("eng, osd", &installed), "eng+osd");
    }

    #[test]
    fn output_is_tidied() {
        assert_eq!(clean("Hello  \n\n\n\nworld\n\x0c"), "Hello\n\nworld");
    }

    #[tokio::test]
    async fn a_missing_binary_is_no_engine() {
        assert_eq!(Tesseract::detect("/nonexistent/tesseract-xyz", "eng").await, None);
    }
}
