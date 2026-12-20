//! Automatic OCR through the runtime: what the OCR model and the main model each receive.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

const OCR_MODEL: &str = "ocr-model";

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ocr").join(name)
}

/// One provider for both routes: requests for `ocr-model` are OCR calls (answered from the
/// picture's bytes, or failed), everything else is the main model.
struct Reader {
    requests: Mutex<Vec<ChatRequest>>,
    ocr_calls: AtomicUsize,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
    fail_ocr: bool,
    hang_ocr: bool,
}

impl Reader {
    fn new(fail_ocr: bool) -> Arc<Self> {
        Self::build(fail_ocr, false)
    }
    fn hanging() -> Arc<Self> {
        Self::build(false, true)
    }
    fn build(fail_ocr: bool, hang_ocr: bool) -> Arc<Self> {
        Arc::new(Reader {
            requests: Mutex::new(Vec::new()),
            ocr_calls: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            most_in_flight: AtomicUsize::new(0),
            fail_ocr,
            hang_ocr,
        })
    }
    fn main_requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().iter().filter(|r| r.model != OCR_MODEL).cloned().collect()
    }
}

fn data_urls(message: &Message) -> Vec<String> {
    message
        .parts
        .iter()
        .flatten()
        .filter_map(|p| p["image_url"]["url"].as_str().map(str::to_string))
        .collect()
}

#[async_trait]
impl Provider for Reader {
    fn name(&self) -> &str {
        "test"
    }
    async fn complete(
        &self,
        request: &ChatRequest,
        _on_chunk: ChunkFn<'_>,
        cancel: &CancellationToken,
    ) -> Result<NormalizedResponse, ProviderError> {
        self.requests.lock().unwrap().push(request.clone());
        if request.model != OCR_MODEL {
            return Ok(text("done"));
        }
        self.ocr_calls.fetch_add(1, Ordering::SeqCst);
        if self.hang_ocr {
            cancel.cancelled().await;
            return Err(ProviderError::Cancelled);
        }
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(60)).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        if self.fail_ocr {
            return Err(ProviderError::BadResponse("ocr is down".into()));
        }
        let url = data_urls(&request.messages[0]).pop().unwrap_or_default();
        Ok(text(&format!("OCR[{}]", url.len())))
    }
}

struct OneSource(Arc<Reader>);

impl ProviderSource for OneSource {
    fn build(&self, _route: &Route) -> anyhow::Result<Arc<dyn Provider>> {
        Ok(self.0.clone())
    }
    fn fallbacks(&self) -> Vec<Route> {
        Vec::new()
    }
}

fn runtime(h: &Harness, yaml: &str, provider: Arc<Reader>) -> Arc<Runtime> {
    let options = RuntimeOptions {
        paths: h.paths.clone(),
        config: config(&format!("{QUIET}title:\n  enabled: false\n{yaml}")),
        platform: "cli".into(),
        provider: None,
        model: None,
        toolsets: None,
        cwd: Some(h.paths.home.clone()),
        yolo: false,
        mode: None,
        resume: None,
        max_turns: None,
    };
    Runtime::with_parts(
        options,
        Arc::new(ApproveAll),
        RuntimeParts {
            route: route("test"),
            provider: provider.clone(),
            source: Arc::new(OneSource(provider)),
            store: Some(h.store.clone() as Arc<dyn Store>),
            memory: None,
            tools: Vec::new(),
        },
    )
    .unwrap()
}

const WITH_OCR: &str = "auxiliary:\n  ocr:\n    model: ocr-model\n";

fn picture(h: &Harness, name: &str, fill: u8) -> String {
    let path = h.paths.home.join(name);
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    bytes.extend(std::iter::repeat_n(fill, 40 + fill as usize));
    std::fs::write(&path, bytes).unwrap();
    path.display().to_string()
}

fn last_user(request: &ChatRequest) -> Message {
    request.messages.iter().rev().find(|m| m.role == Role::User).unwrap().clone()
}

#[tokio::test]
async fn the_ocr_model_reads_the_picture_and_the_main_model_gets_text() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, WITH_OCR, provider.clone());
    rt.queue_image(&picture(&h, "nota.png", 1)).unwrap();
    let (sink, mut rx) = EventSink::channel();
    rt.run_turn("apa isinya?".into(), sink).await.unwrap();

    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 1);
    let ocr = provider.requests.lock().unwrap().iter().find(|r| r.model == OCR_MODEL).cloned().unwrap();
    assert!(ocr.messages[0].text().contains("Transcribe all the text"));
    assert_eq!(data_urls(&ocr.messages[0]).len(), 1);

    let main = last_user(&provider.main_requests()[0]);
    assert!(data_urls(&main).is_empty(), "the main model gets no picture");
    assert!(main.text().contains("<attachment-text>"));
    assert!(main.text().contains("--- nota.png (read by ocr-model) ---\nOCR["));
    assert!(main.text().starts_with("apa isinya?"));
    // The user sees their own words only.
    let history = rt.history();
    assert_eq!(crate::messages::user_visible_text(&history[0]), "apa isinya?");
    let reading = statuses(&drain(&mut rx), StatusKind::Reading);
    assert!(reading[0].starts_with("Reading 1 attachment (ocr-model)"), "{reading:?}");
    assert!(reading[1].starts_with("Attachments ready: 1 piece read ("), "{reading:?}");
}

#[tokio::test]
async fn a_picture_read_once_comes_from_the_cache() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, WITH_OCR, provider.clone());
    let path = picture(&h, "nota.png", 2);
    rt.queue_image(&path).unwrap();
    rt.run_turn("satu".into(), EventSink::none()).await.unwrap();
    rt.queue_image(&path).unwrap();
    rt.run_turn("dua".into(), EventSink::none()).await.unwrap();
    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 1);
    let main = last_user(&provider.main_requests()[1]);
    assert!(main.text().contains("(read by ocr-model, cached)"), "{}", main.text());
}

#[tokio::test]
async fn several_pictures_are_read_side_by_side_in_order() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, &format!("{WITH_OCR}ocr:\n  max_parallel: 3\n"), provider.clone());
    for (i, name) in ["a.png", "b.png", "c.png", "d.png"].iter().enumerate() {
        rt.queue_image(&picture(&h, name, 10 + i as u8)).unwrap();
    }
    rt.run_turn("baca semua".into(), EventSink::none()).await.unwrap();
    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 4);
    let most = provider.most_in_flight.load(Ordering::SeqCst);
    assert!((2..=3).contains(&most), "at most 3 at once, and more than one: {most}");
    let text = last_user(&provider.main_requests()[0]).text().to_string();
    let at = |n: &str| text.find(&format!("--- {n} (read by")).unwrap();
    assert!(at("a.png") < at("b.png") && at("b.png") < at("c.png") && at("c.png") < at("d.png"));
}

#[tokio::test]
async fn without_an_ocr_model_the_main_model_reads_the_picture_itself() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, "", provider.clone());
    rt.queue_image(&picture(&h, "foto.png", 3)).unwrap();
    rt.run_turn("lihat".into(), EventSink::none()).await.unwrap();
    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 0);
    let main = last_user(&provider.main_requests()[0]);
    assert_eq!(data_urls(&main).len(), 1);
    assert_eq!(main.text(), "lihat", "nothing added for a plain picture");
}

#[tokio::test]
async fn when_the_ocr_model_fails_the_main_model_gets_the_picture() {
    let h = harness();
    let provider = Reader::new(true);
    let rt = runtime(&h, WITH_OCR, provider.clone());
    rt.queue_image(&picture(&h, "foto.png", 4)).unwrap();
    let report = rt.run_turn("lihat".into(), EventSink::none()).await.unwrap();
    assert!(report.error.is_none());
    let main = last_user(&provider.main_requests()[0]);
    assert_eq!(data_urls(&main).len(), 1, "the picture went to the main model");
}

#[tokio::test]
async fn a_pdf_with_text_rides_as_text_without_ocr() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, WITH_OCR, provider.clone());
    let reply = rt.queue_image(&fixture("digital.pdf").display().to_string()).unwrap();
    assert!(reply.contains("digital.pdf"), "{reply}");
    rt.run_turn("ringkas".into(), EventSink::none()).await.unwrap();
    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 0, "the text layer needs no OCR");
    let main = last_user(&provider.main_requests()[0]);
    assert!(data_urls(&main).is_empty());
    assert!(main.text().contains("--- digital.pdf, page 1 (text in the PDF) ---"));
    assert!(main.text().contains("INV-2026-0042"));
    assert!(main.text().contains("--- digital.pdf, page 2 (text in the PDF) ---"));
}

#[tokio::test]
async fn a_scanned_pdf_is_read_page_by_page() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, WITH_OCR, provider.clone());
    rt.queue_image(&fixture("scan.pdf").display().to_string()).unwrap();
    rt.run_turn("ringkas".into(), EventSink::none()).await.unwrap();
    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 2);
    let main = last_user(&provider.main_requests()[0]);
    assert!(data_urls(&main).is_empty());
    assert!(main.text().contains("--- scan.pdf, page 1 (read by ocr-model) ---"));
    assert!(main.text().contains("--- scan.pdf, page 2 (read by ocr-model) ---"));
}

#[tokio::test]
async fn without_an_ocr_model_a_scanned_pdf_goes_to_the_main_model_as_pictures() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, "ocr:\n  max_pages: 1\n", provider.clone());
    rt.queue_image(&fixture("scan.pdf").display().to_string()).unwrap();
    rt.run_turn("ringkas".into(), EventSink::none()).await.unwrap();
    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 0);
    let main = last_user(&provider.main_requests()[0]);
    assert_eq!(data_urls(&main).len(), 1, "page 1 as a picture");
    assert!(data_urls(&main)[0].starts_with("data:image/jpeg;base64,"));
    assert!(main.text().contains("read it yourself from the attached picture 1"));
    assert!(main.text().contains("Pages 2–2 were not read"));
}

#[tokio::test]
async fn a_model_that_cannot_see_is_told_instead_of_sent_pictures() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(
        &h,
        "ocr:\n  main_model_sees: false\n  tesseract: /nonexistent/tesseract\n",
        provider.clone(),
    );
    rt.queue_image(&picture(&h, "foto.png", 5)).unwrap();
    rt.run_turn("lihat".into(), EventSink::none()).await.unwrap();
    let main = last_user(&provider.main_requests()[0]);
    assert!(data_urls(&main).is_empty());
    assert!(
        main.text().contains("--- foto.png ---\nCould not be read: no OCR engine is set up"),
        "{}",
        main.text()
    );
}

#[tokio::test]
async fn off_keeps_the_old_way() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, &format!("{WITH_OCR}ocr:\n  mode: off\n"), provider.clone());
    rt.queue_image(&picture(&h, "foto.png", 6)).unwrap();
    rt.queue_image(&fixture("digital.pdf").display().to_string()).unwrap();
    rt.run_turn("lihat".into(), EventSink::none()).await.unwrap();
    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 0);
    let main = last_user(&provider.main_requests()[0]);
    assert_eq!(data_urls(&main).len(), 1);
    assert!(main.text().contains("The user attached digital.pdf, saved at"));
}

#[tokio::test]
async fn local_mode_reads_with_tesseract_when_installed() {
    if Tesseract::detect("tesseract", "eng").await.is_none() {
        eprintln!("skipped: Tesseract is not installed");
        return;
    }
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, &format!("{WITH_OCR}ocr:\n  mode: local\n"), provider.clone());
    rt.queue_image(&fixture("teks.png").display().to_string()).unwrap();
    rt.run_turn("berapa?".into(), EventSink::none()).await.unwrap();
    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 0, "Tesseract went first and read it");
    let main = last_user(&provider.main_requests()[0]);
    assert!(main.text().contains("(read by Tesseract"), "{}", main.text());
    assert!(main.text().contains("75.000"));
}

#[tokio::test]
async fn interrupting_while_the_files_are_read_ends_the_turn() {
    let h = harness();
    let provider = Reader::hanging();
    let rt = runtime(&h, WITH_OCR, provider.clone());
    rt.queue_image(&picture(&h, "foto.png", 7)).unwrap();
    let turn = {
        let rt = rt.clone();
        tokio::spawn(async move { rt.run_turn("lihat".into(), EventSink::none()).await.unwrap() })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    rt.interrupt();
    let outcome = tokio::time::timeout(Duration::from_secs(5), turn).await.expect("stops").unwrap();
    assert!(outcome.interrupted);
    assert!(provider.main_requests().is_empty(), "the main model was not asked");
    assert!(!rt.agent().is_busy());
}

use crate::ocr::local::Tesseract;
