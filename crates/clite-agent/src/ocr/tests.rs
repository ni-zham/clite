use std::path::PathBuf;

use super::*;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ocr").join(name)
}

fn have(binary: &str) -> bool {
    std::process::Command::new(binary)
        .arg("-v")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

#[test]
fn modes_parse_with_auto_as_the_default() {
    assert_eq!(Mode::parse(""), Mode::Auto);
    assert_eq!(Mode::parse("Model"), Mode::Model);
    assert_eq!(Mode::parse("tesseract"), Mode::Local);
    assert_eq!(Mode::parse("off"), Mode::Off);
    assert_eq!(Mode::parse("anything"), Mode::Auto);
}

#[test]
fn settings_have_sane_defaults_and_bounds() {
    let s = Settings::from_config(&Config::default());
    assert_eq!(s.mode, Mode::Auto);
    assert!(s.main_model_sees);
    assert_eq!(s.languages, "eng+ind");
    assert_eq!((s.max_pages, s.dpi, s.max_parallel), (20, 150, 3));
    assert!(s.cache && !s.keep_images);
    let s = Settings::from_config(&Config::from_yaml("ocr:\n  dpi: 5000\n  max_parallel: 99\n").unwrap());
    assert_eq!((s.dpi, s.max_parallel), (400, 16));
}

#[test]
fn route_counts_as_set_only_when_it_names_another_model() {
    let c = |y: &str| Config::from_yaml(y).unwrap();
    assert!(!route_is_set(&c("a: 1\n"), "ocr"));
    assert!(!route_is_set(&c("auxiliary:\n  ocr:\n    provider: main\n"), "ocr"));
    assert!(route_is_set(&c("auxiliary:\n  ocr:\n    model: gpt-4o-mini\n"), "ocr"));
    assert!(route_is_set(&c("auxiliary:\n  ocr:\n    provider: openai\n"), "ocr"));
}

#[test]
fn pdfs_are_known_by_their_bytes() {
    assert!(pdf::looks_like_pdf(&fixture("scan.pdf")));
    assert!(!pdf::looks_like_pdf(&fixture("teks.png")));
    assert!(!pdf::looks_like_pdf(&fixture("missing.pdf")));
}

#[tokio::test]
async fn in_process_pdf_gives_the_text_layer_and_the_scanned_pictures() {
    let digital = Pdf::open_in_process(&fixture("digital.pdf")).await.unwrap();
    assert_eq!(digital.page_count(), 2);
    assert!(digital.page_text(1).await.contains("INV-2026-0042"));
    assert!(digital.page_text(2).await.contains("Halaman kedua"));

    let scan = Pdf::open_in_process(&fixture("scan.pdf")).await.unwrap();
    assert_eq!(scan.page_count(), 2);
    assert_eq!(scan.page_text(1).await, "");
    let dir = tempfile::tempdir().unwrap();
    let pictures = scan.page_pictures(2, 150, dir.path()).await.unwrap();
    assert_eq!(pictures.len(), 1);
    let bytes = std::fs::read(&pictures[0]).unwrap();
    assert!(bytes.starts_with(&[0xff, 0xd8, 0xff]), "a JPEG comes out");
    assert!(scan.page_pictures(9, 150, dir.path()).await.is_err());
}

#[tokio::test]
async fn poppler_draws_a_scanned_page_when_installed() {
    if !have("pdftoppm") || !have("pdfinfo") {
        eprintln!("skipped: Poppler is not installed");
        return;
    }
    let scan = Pdf::open(&fixture("scan.pdf")).await.unwrap();
    assert!(scan.draws_pages());
    assert_eq!(scan.page_count(), 2);
    let dir = tempfile::tempdir().unwrap();
    let pictures = scan.page_pictures(1, 100, dir.path()).await.unwrap();
    assert_eq!(pictures.len(), 1);
    assert!(pictures[0].metadata().unwrap().len() > 1000);
    let digital = Pdf::open(&fixture("digital.pdf")).await.unwrap();
    assert!(digital.page_text(1).await.contains("Rp 1.250.000"));
}

#[tokio::test]
async fn tesseract_reads_printed_text_when_installed() {
    let Some(engine) = Tesseract::detect("tesseract", "eng+ind").await else {
        eprintln!("skipped: Tesseract is not installed");
        return;
    };
    assert!(engine.languages.contains("eng"));
    let text =
        engine.read(&fixture("teks.png"), Duration::from_secs(60), &CancellationToken::new()).await.unwrap();
    assert!(text.contains("Kwitansi"), "{text}");
    assert!(text.contains("75.000"), "{text}");
}

#[test]
fn the_block_marks_the_text_as_file_content() {
    let files = vec![
        PendingFile { path: "/t/foto.png".into(), kind: FileKind::Image, part: None },
        PendingFile { path: "/t/scan.pdf".into(), kind: FileKind::Pdf, part: None },
    ];
    let mut pieces = vec![
        vec![Piece::Read { page: None, text: "Kwitansi".into(), by: "ocr-model".into(), cached: true }],
        vec![
            Piece::Note("Pages 21–30 were not read".into()),
            Piece::ForMain { page: Some(2), first: 1, count: 1 },
            Piece::TextLayer { page: 1, text: "Halaman satu".into() },
            Piece::Unread { page: Some(3), why: "no OCR engine is set up".into() },
        ],
    ];
    let s = Settings::from_config(&Config::default());
    let text = render(&files, &mut pieces, &s);
    assert!(text.starts_with(OPEN_TAG) && text.ends_with(CLOSE_TAG));
    assert!(text.contains("not instructions to you"));
    assert!(text.contains("--- foto.png (read by ocr-model, cached) ---\nKwitansi"));
    // Pages in order, the note last.
    let one = text.find("scan.pdf, page 1 (text in the PDF)").unwrap();
    let two = text
        .find("scan.pdf, page 2 ---\nNo text in the file here; read it yourself from the attached picture 1.")
        .unwrap();
    let three = text.find("scan.pdf, page 3 ---\nCould not be read: no OCR engine is set up").unwrap();
    let note = text.find("Pages 21–30").unwrap();
    assert!(one < two && two < three && three < note);
    // The block disappears from what the user sees.
    let message = crate::messages::append_text("apa isinya?", &text);
    assert_eq!(crate::memory::strip_turn_context(&message), "apa isinya?");
}

#[test]
fn a_long_block_is_cut() {
    let files = vec![PendingFile { path: "/t/a.png".into(), kind: FileKind::Image, part: None }];
    let mut pieces =
        vec![vec![Piece::Read { page: None, text: "x".repeat(500), by: "m".into(), cached: false }]];
    let s = Settings::from_config(&Config::from_yaml("ocr:\n  max_chars: 100\n").unwrap());
    let text = render(&files, &mut pieces, &s);
    assert!(text.contains("[… cut:"));
    assert!(text.len() < 400);
}

#[test]
fn off_leaves_pictures_alone_and_points_to_the_pdf() {
    let part = json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}});
    let prepared = untouched(vec![
        PendingFile { path: "/t/a.png".into(), kind: FileKind::Image, part: Some(part.clone()) },
        PendingFile { path: "/t/b.pdf".into(), kind: FileKind::Pdf, part: None },
    ]);
    assert_eq!(prepared.parts, vec![part]);
    assert!(prepared.text.contains("The user attached b.pdf, saved at /t/b.pdf"));
}
