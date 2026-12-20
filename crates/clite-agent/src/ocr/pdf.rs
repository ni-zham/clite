//! The pages of a PDF: how many, the text a page already carries (a PDF made on a computer),
//! and a picture of a page that carries none (a scan). Poppler's `pdfinfo`, `pdftotext` and
//! `pdftoppm` do this best when installed; without them the file is read in-process, which
//! finds the text layer and the JPEG a scanner put on each page, but cannot draw a page.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::process::Command;

const TOOL_TIMEOUT: Duration = Duration::from_secs(60);
/// Decompressed bytes one page's text may take in-process.
const TEXT_LIMIT: usize = 20_000_000;

#[derive(Clone)]
pub enum Pdf {
    Poppler { path: PathBuf, pages: u32 },
    InProcess { doc: Arc<lopdf::Document>, pages: Vec<(u32, lopdf::ObjectId)> },
}

impl Pdf {
    /// Open a PDF with Poppler when it is installed, else in-process.
    pub async fn open(path: &Path) -> anyhow::Result<Pdf> {
        if let Some(pages) = poppler_pages(path).await {
            return Ok(Pdf::Poppler { path: path.to_path_buf(), pages });
        }
        Pdf::open_in_process(path).await
    }

    /// Open a PDF without Poppler.
    pub async fn open_in_process(path: &Path) -> anyhow::Result<Pdf> {
        let bytes = tokio::fs::read(path).await?;
        let doc = tokio::task::spawn_blocking(move || lopdf::Document::load_mem(&bytes))
            .await?
            .map_err(|e| anyhow::anyhow!("cannot read the PDF: {e}"))?;
        if doc.is_encrypted() {
            anyhow::bail!("the PDF is password-protected");
        }
        let pages = doc.get_pages().into_iter().collect();
        Ok(Pdf::InProcess { doc: Arc::new(doc), pages })
    }

    pub fn page_count(&self) -> u32 {
        match self {
            Pdf::Poppler { pages, .. } => *pages,
            Pdf::InProcess { pages, .. } => pages.len() as u32,
        }
    }

    /// Whether a page can be drawn (Poppler), not only mined for its pictures.
    pub fn draws_pages(&self) -> bool {
        matches!(self, Pdf::Poppler { .. })
    }

    /// The text layer of page `page` (1-based); empty for a scanned page.
    pub async fn page_text(&self, page: u32) -> String {
        match self {
            Pdf::Poppler { path, .. } => {
                let mut command = Command::new("pdftotext");
                command.args(["-layout", "-enc", "UTF-8", "-f", &page.to_string(), "-l", &page.to_string()]);
                command.arg(path).arg("-");
                run(command)
                    .await
                    .map(|out| String::from_utf8_lossy(&out).replace('\x0c', ""))
                    .unwrap_or_default()
            }
            Pdf::InProcess { doc, .. } => {
                let doc = doc.clone();
                tokio::task::spawn_blocking(move || {
                    doc.extract_text_with_limit(&[page], TEXT_LIMIT).unwrap_or_default()
                })
                .await
                .unwrap_or_default()
            }
        }
        .trim()
        .to_string()
    }

    /// Pictures of page `page` written under `dir`: the page drawn at `dpi` (Poppler), else the
    /// JPEG images placed on it. Empty when the page has none that can be taken out.
    pub async fn page_pictures(&self, page: u32, dpi: u32, dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
        tokio::fs::create_dir_all(dir).await?;
        match self {
            Pdf::Poppler { path, .. } => {
                let prefix = dir.join(format!("page-{page}"));
                let mut command = Command::new("pdftoppm");
                command.args(["-jpeg", "-jpegopt", "quality=85", "-singlefile", "-r", &dpi.to_string()]);
                command.args(["-f", &page.to_string(), "-l", &page.to_string()]);
                command.arg(path).arg(&prefix);
                run(command).await?;
                let out = prefix.with_extension("jpg");
                if !out.exists() {
                    anyhow::bail!("pdftoppm drew nothing for page {page}");
                }
                Ok(vec![out])
            }
            Pdf::InProcess { doc, pages } => {
                let Some((_, id)) = pages.iter().find(|(n, _)| *n == page).copied() else {
                    anyhow::bail!("the PDF has no page {page}");
                };
                let doc = doc.clone();
                let dir = dir.to_path_buf();
                tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<PathBuf>> {
                    let mut written = Vec::new();
                    for (index, image) in doc.get_page_images(id).unwrap_or_default().iter().enumerate() {
                        let jpeg =
                            image.filters.as_ref().is_some_and(|f| f.len() == 1 && f[0] == "DCTDecode");
                        // A scanner's page is one big picture; skip logos and icons.
                        if !jpeg || image.width < 300 || image.height < 300 {
                            continue;
                        }
                        let out = dir.join(format!("page-{page}-{}.jpg", index + 1));
                        std::fs::write(&out, image.content)?;
                        written.push(out);
                    }
                    Ok(written)
                })
                .await?
            }
        }
    }
}

/// Whether the file starts like a PDF.
pub fn looks_like_pdf(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 5];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"%PDF-"
}

async fn poppler_pages(path: &Path) -> Option<u32> {
    let mut command = Command::new("pdfinfo");
    command.arg(path);
    let out = run(command).await.ok()?;
    String::from_utf8_lossy(&out)
        .lines()
        .find_map(|l| l.strip_prefix("Pages:").and_then(|n| n.trim().parse().ok()))
}

async fn run(mut command: Command) -> anyhow::Result<Vec<u8>> {
    command.stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = match tokio::time::timeout(TOOL_TIMEOUT, command.output()).await {
        Err(_) => anyhow::bail!("took longer than {}s", TOOL_TIMEOUT.as_secs()),
        Ok(result) => result?,
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("{}", err.lines().last().unwrap_or("failed").trim());
    }
    Ok(out.stdout)
}
