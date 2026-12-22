//! Automatic OCR through the runtime: what the OCR model and the main model each receive.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

const OCR_MODEL: &str = "ocr-model";
/// What each answered OCR call reports.
const OCR_USAGE: Usage = Usage {
    input_tokens: 1000,
    output_tokens: 50,
    cache_read_tokens: 0,
    cache_write_tokens: 0,
    reasoning_tokens: 0,
};

fn fixture(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ocr").join(name)
}

/// How the OCR model behaves.
enum Ocr {
    /// Answers from the picture's bytes.
    Answers,
    /// Answers with no text (and still reports what the call used).
    Empty,
    Fails,
    /// Answers this many calls, then hangs until interrupted.
    HangsAfter(usize),
}

/// One provider for both routes: requests for `ocr-model` are OCR calls, everything else is the
/// main model.
struct Reader {
    requests: Mutex<Vec<ChatRequest>>,
    ocr_calls: AtomicUsize,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
    ocr: Ocr,
}

impl Reader {
    fn new(fail_ocr: bool) -> Arc<Self> {
        Self::build(if fail_ocr { Ocr::Fails } else { Ocr::Answers })
    }
    fn hanging() -> Arc<Self> {
        Self::build(Ocr::HangsAfter(0))
    }
    fn build(ocr: Ocr) -> Arc<Self> {
        Arc::new(Reader {
            requests: Mutex::new(Vec::new()),
            ocr_calls: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            most_in_flight: AtomicUsize::new(0),
            ocr,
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
        let earlier = self.ocr_calls.fetch_add(1, Ordering::SeqCst);
        if matches!(self.ocr, Ocr::HangsAfter(n) if earlier >= n) {
            cancel.cancelled().await;
            return Err(ProviderError::Cancelled);
        }
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(60)).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        let answer = match self.ocr {
            Ocr::Fails => return Err(ProviderError::BadResponse("ocr is down".into())),
            Ocr::Empty => String::new(),
            _ => format!("OCR[{}]", data_urls(&request.messages[0]).pop().unwrap_or_default().len()),
        };
        Ok(NormalizedResponse { usage: Some(OCR_USAGE), ..text(&answer) })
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
    assert!(!rt.is_busy());
}

// ── what reading costs ───────────────────────────────────────────────────────────────────

/// USD per million tokens. A main call (100 in, 10 out) costs $0.0002, an OCR call (1000 in,
/// 50 out) $0.0022.
const PRICED: &str = "pricing:\n  overrides:\n    test-model: {input: 1.0, output: 10.0}\n    ocr-model: {input: 2.0, output: 4.0}\n";
const MAIN_COST: f64 = 0.0002;
const OCR_COST: f64 = 0.0022;

fn tokens(usage: Usage) -> (u64, u64) {
    (usage.input_tokens, usage.output_tokens)
}

fn assert_cost(got: Option<f64>, want: f64) {
    assert!(got.is_some_and(|c| (c - want).abs() < 1e-12), "{got:?}, not {want}");
}

/// What the store holds for the session: tokens, model calls and cost.
fn stored(h: &Harness, id: &str) -> ((u64, u64), u64, Option<f64>) {
    let info = h.store.get_session(id).unwrap().expect("a stored session");
    let (calls, cost) = h.store.session_cost(id).unwrap();
    (tokens(info.usage), calls, cost)
}

#[tokio::test]
async fn what_the_ocr_model_used_counts_for_the_turn_and_the_session() {
    let h = harness();
    let provider = Reader::new(false);
    let rt = runtime(&h, &format!("{WITH_OCR}{PRICED}"), provider.clone());
    let (a, b) = (picture(&h, "a.png", 1), picture(&h, "b.png", 2));
    rt.queue_image(&a).unwrap();
    rt.queue_image(&b).unwrap();
    let (sink, mut rx) = EventSink::channel();
    let report = rt.run_turn_report("baca".into(), sink).await.unwrap();

    // Two pictures and the main model's answer, each at its own model's price.
    let total = 2.0 * OCR_COST + MAIN_COST;
    assert_eq!((tokens(report.usage), report.api_calls), ((2100, 110), 3));
    assert_cost(report.cost_usd, total);
    assert_eq!((tokens(rt.usage()), rt.api_call_total()), ((2100, 110), 3));
    assert_cost(rt.cost_usd(), total);
    // The session was new when the files were read; the store has it all the same.
    let (kept, calls, cost) = stored(&h, &rt.session_id());
    assert_eq!((kept, calls), ((2100, 110), 3));
    assert_cost(cost, total);
    let shown = rt.slash("/usage").await.text;
    assert!(shown.contains(&format!("Estimated cost:     ${total:.4}")), "{shown}");
    assert!(!shown.contains("Not in the cost"), "both models have a price: {shown}");
    // The surface hears of every call, and the context gauge only follows the conversation.
    let heard: Vec<(String, u64)> = drain(&mut rx)
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::Usage { usage, model } => Some((model, usage.input_tokens)),
            _ => None,
        })
        .collect();
    let ocr = (OCR_MODEL.to_string(), 1000);
    assert_eq!(heard, vec![ocr.clone(), ocr, ("test-model".to_string(), 100)]);
    assert_eq!(rt.context_usage().used_tokens, 100);

    // From the cache: nothing more is spent on reading.
    rt.queue_image(&a).unwrap();
    let report = rt.run_turn_report("lagi".into(), EventSink::none()).await.unwrap();
    assert_eq!((tokens(report.usage), report.api_calls), ((100, 10), 1));
    assert_cost(report.cost_usd, MAIN_COST);
    assert_cost(rt.cost_usd(), total + MAIN_COST);
}

#[tokio::test]
async fn an_ocr_call_is_priced_at_its_own_provider() {
    let h = harness();
    let provider = Reader::new(false);
    let yaml = "auxiliary:\n  ocr:\n    provider: mock\n    model: ocr-model\n\
        pricing:\n  overrides:\n    \"mock:ocr-model\": {input: 2.0, output: 4.0}\n    \
        \"test:ocr-model\": {input: 900.0, output: 900.0}\n";
    let rt = runtime(&h, yaml, provider.clone());
    rt.queue_image(&picture(&h, "nota.png", 1)).unwrap();
    let report = rt.run_turn_report("baca".into(), EventSink::none()).await.unwrap();
    assert_eq!(provider.ocr_calls.load(Ordering::SeqCst), 1);
    // The main model has no price here: its tokens count, its cost is not guessed, and /usage
    // does not pass the OCR model's share off as the whole.
    assert_eq!(tokens(report.usage), (1100, 60));
    assert_cost(report.cost_usd, OCR_COST);
    let id = rt.session_id();
    for reopened in [false, true] {
        if reopened {
            rt.slash("/new").await;
            assert!(!rt.slash("/usage").await.text.contains("Not in the cost"), "nothing was called yet");
            rt.slash(&format!("/resume {id}")).await;
        }
        let shown = rt.slash("/usage").await.text;
        assert!(shown.contains(&format!("Estimated cost:     ${OCR_COST:.4}\n")), "{shown}");
        assert!(shown.contains("Not in the cost:    test-model (no price known"), "{shown}");
    }
}

#[tokio::test]
async fn an_empty_ocr_answer_is_paid_for_and_a_failed_call_is_not() {
    for (ocr, spent, calls) in [(Ocr::Empty, (1100, 60), 2), (Ocr::Fails, (100, 10), 1)] {
        let h = harness();
        let rt = runtime(&h, WITH_OCR, Reader::build(ocr));
        rt.queue_image(&picture(&h, "foto.png", 1)).unwrap();
        let report = rt.run_turn_report("lihat".into(), EventSink::none()).await.unwrap();
        assert_eq!((tokens(report.usage), report.api_calls), (spent, calls));
        assert_eq!(report.cost_usd, None, "nothing here has a price");
    }
}

#[tokio::test]
async fn reading_that_was_interrupted_still_counts_what_it_spent() {
    let h = harness();
    let provider = Reader::build(Ocr::HangsAfter(1));
    let rt = runtime(&h, &format!("{WITH_OCR}{PRICED}ocr:\n  max_parallel: 1\n"), provider.clone());
    rt.queue_image(&picture(&h, "a.png", 1)).unwrap();
    rt.queue_image(&picture(&h, "b.png", 2)).unwrap();
    let turn = {
        let rt = rt.clone();
        tokio::spawn(async move { rt.run_turn_report("baca".into(), EventSink::none()).await.unwrap() })
    };
    // The first picture was read; the second hangs.
    tokio::time::timeout(Duration::from_secs(5), async {
        while provider.ocr_calls.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the second call starts");
    rt.interrupt();
    let report = tokio::time::timeout(Duration::from_secs(5), turn).await.expect("stops").unwrap();
    assert!(report.interrupted);
    assert_eq!((tokens(report.usage), report.api_calls), ((1000, 50), 1));
    assert_cost(report.cost_usd, OCR_COST);
    assert_cost(rt.cost_usd(), OCR_COST);
    // What the user sent is kept, with where the files are.
    let sent = rt.agent().messages();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text().starts_with("baca\n\n") && sent[0].text().contains("b.png"), "{}", sent[0].text());
    assert_eq!(rt.history()[0].text(), "baca");
    assert!(std::fs::read_dir(h.paths.home.join("cache/ocr-pages")).unwrap().next().is_none());

    // The next message goes on from there, with what was spent before.
    rt.run_turn("tidak jadi".into(), EventSink::none()).await.unwrap();
    assert!(provider.main_requests()[0].messages.iter().any(|m| m.text().starts_with("baca")));
    let (kept, calls, cost) = stored(&h, &rt.session_id());
    assert_eq!((kept, calls), ((1100, 60), 2));
    assert_cost(cost, OCR_COST + MAIN_COST);
}

use crate::ocr::local::Tesseract;
