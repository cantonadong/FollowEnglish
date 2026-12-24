//! Opened videos: preparation for the browser, subtitles and their on-disk cache.

use crate::media::{self, Cancel};
use crate::server::Reply;
use crate::store::{self, app_dir, data_dir};
use crate::subs::{build_sentences, parse_whisper_words, Sentence};
use crate::win;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

const VIDEO_EXTS: [&str; 8] = ["mp4", "m4v", "mov", "avi", "mkv", "flv", "webm", "wmv"];

/// Sentences stay on disk and are read when the page asks for them.
#[derive(Clone, Default)]
struct Job {
    status: &'static str,
    percent: u32,
    error: Option<String>,
    original: Option<PathBuf>,
    source: Value,
    warning: Option<String>,
}

#[derive(Default)]
struct State {
    jobs: HashMap<String, Job>,
    /// Running subtitle actions; one recognition at a time overall.
    actions: HashMap<String, Arc<Cancel>>,
    recognizing: bool,
}

fn state() -> MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn update(id: &str, change: impl FnOnce(&mut Job)) {
    if let Some(job) = state().jobs.get_mut(id) {
        change(job);
    }
}

/// Existing installs keep their cache where the former Node server stored it.
fn processed_dir() -> PathBuf {
    let former = app_dir().join("backend").join("processed");
    if former.is_dir() { former } else { data_dir().join("processed") }
}

fn valid_id(id: &str) -> bool {
    let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    match id.split_once('-') {
        Some((a, b)) => hash(a) && hash(b),
        None => hash(id),
    }
}

fn cached_video(dir: &Path) -> Option<PathBuf> {
    ["video.mp4", "video.webm"].iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

pub fn media_file(id: &str, name: &str) -> Option<PathBuf> {
    (valid_id(id) && matches!(name, "video.mp4" | "video.webm"))
        .then(|| processed_dir().join(id).join(name))
        .filter(|p| p.is_file())
}

/// Must stay byte-identical to the former Node implementation: cached videos and
/// the positions saved in the browser are both keyed by it.
fn job_id(video: &str, size: u64, seconds: u64, nanos: u32) -> String {
    let millis = seconds as f64 * 1000.0 + nanos as f64 / 1e6;
    let name = Value::from(video.to_lowercase());
    win::sha256_hex(format!("[{name},{size},{millis}]").as_bytes())
}

fn read_sentences(dir: &Path) -> Option<Vec<Sentence>> {
    serde_json::from_slice(&std::fs::read(dir.join("subtitles.json")).ok()?).ok()
}

fn with_index(sentences: &[Sentence]) -> Value {
    sentences
        .iter()
        .enumerate()
        .map(|(index, s)| json!({ "index": index, "start": s.start, "end": s.end, "text": s.text }))
        .collect()
}

fn write_sentences(dir: &Path, sentences: &[Sentence]) -> Result<(), String> {
    store::replace_file(&dir.join("subtitles.json"), with_index(sentences).to_string().as_bytes())
}

/// Finds a job in memory, or adopts a finished one from disk after a restart.
fn find(id: &str) -> Option<Job> {
    if !valid_id(id) {
        return None;
    }
    if let Some(job) = state().jobs.get(id) {
        return Some(job.clone());
    }
    let dir = processed_dir().join(id);
    cached_video(&dir)?;
    let sentences = read_sentences(&dir)?;
    // Old caches kept the word stream; rebuilding repairs earlier joining bugs.
    if !dir.join("subtitles.edited").exists() {
        if let Ok(raw) = std::fs::read_to_string(dir.join("words.json")) {
            let rebuilt = build_sentences(parse_whisper_words(&raw));
            if !rebuilt.is_empty() && rebuilt != sentences {
                let _ = write_sentences(&dir, &rebuilt);
            }
        }
    }
    let original = std::fs::read(dir.join(".source.json")).ok().and_then(|raw| serde_json::from_slice(&raw).ok());
    let job = Job { status: "ready", percent: 100, original, ..Default::default() };
    Some(state().jobs.entry(id.to_string()).or_insert(job).clone())
}

pub fn status(id: &str) -> Reply {
    match find(id) {
        Some(job) => Reply::Json(200, json!({
            "status": job.status, "percent": job.percent, "elapsedSeconds": 0, "errorMessage": job.error,
        })),
        None => Reply::error(404, "任务不存在"),
    }
}

pub fn subtitles(id: &str) -> Reply {
    let Some(job) = find(id) else { return Reply::error(404, "任务不存在") };
    let dir = processed_dir().join(id);
    let ready = (job.status == "ready").then(|| Some((read_sentences(&dir)?, cached_video(&dir)?))).flatten();
    let Some((sentences, video)) = ready else { return Reply::error(409, "字幕尚未生成完成") };
    Reply::Json(200, json!({
        "sentences": with_index(&sentences),
        "videoFile": video.file_name().map(|n| n.to_string_lossy().into_owned()),
        "canSelectSource": job.original.is_some(),
        "source": job.source,
        "warning": job.warning,
    }))
}

// ---------------------------------------------------------------- opening

pub fn open_local(gone: impl Fn() -> bool) -> Reply {
    static PICKING: AtomicBool = AtomicBool::new(false);
    if PICKING.swap(true, Ordering::SeqCst) {
        return Reply::error(409, "视频选择窗口已打开。");
    }
    let picked = win::pick_video_in_child(gone);
    PICKING.store(false, Ordering::SeqCst);
    match picked {
        Ok(Some(video)) => match open(&video) {
            Ok(id) => Reply::Json(200, json!({ "jobId": id })),
            Err(error) => Reply::error(400, error),
        },
        Ok(None) => Reply::Empty(204),
        Err(error) => Reply::error(500, error),
    }
}

fn open(video: &str) -> Result<String, String> {
    let path = PathBuf::from(video);
    let ext = extension(&path);
    if !VIDEO_EXTS.contains(&ext.as_str()) {
        return Err("不支持的视频文件格式。".into());
    }
    let meta = std::fs::metadata(&path).map_err(|e| e.to_string())?;
    let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).unwrap_or_default();
    let id = job_id(video, meta.len(), modified.as_secs(), modified.subsec_nanos());
    {
        let mut state = state();
        // Already being prepared, or a subtitle action is about to update it.
        if state.actions.contains_key(&id) || state.jobs.get(&id).is_some_and(|job| !matches!(job.status, "ready" | "error")) {
            return Ok(id);
        }
        state.jobs.insert(id.clone(), Job { status: "preparing", ..Default::default() });
    }
    let job = id.clone();
    std::thread::spawn(move || {
        let result = prepare(&job, &path);
        update(&job, |job| match result {
            Ok((source, warning)) => {
                *job = Job { status: "ready", percent: 100, error: None, original: Some(path), source, warning };
            }
            Err(error) => {
                job.status = "error";
                job.error = Some(error);
            }
        });
    });
    Ok(id)
}

fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn prepare(id: &str, original: &Path) -> Result<(Value, Option<String>), String> {
    let dir = processed_dir().join(id);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    if cached_video(&dir).is_none() {
        prepare_video(id, original, &dir)?;
    }
    let key = store::video_key(original);
    let mut selection = store::load_state(&key);
    let (sentences, warning) = match store::resolve_open(original, &mut selection) {
        Ok(sentences) => (sentences, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let _ = store::save_state(&key, &selection); // still playable without it
    std::fs::write(dir.join(".source.json"), json!(original).to_string()).map_err(|e| e.to_string())?;
    write_sentences(&dir, &sentences)?;
    Ok((json!(selection.source), warning))
}

/// Links files the browser can already play; otherwise remuxes or transcodes them.
fn prepare_video(id: &str, original: &Path, dir: &Path) -> Result<(), String> {
    let probe = media::probe(original)?;
    let empty = Vec::new();
    let streams = probe["streams"].as_array().unwrap_or(&empty);
    let text = |v: &Value, k: &str| v[k].as_str().unwrap_or("").to_string();
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0)
        .ok_or("文件中没有视频画面")?;
    let audio = streams.iter().find(|s| s["codec_type"] == "audio");
    let (codec, pixels) = (text(video, "codec_name"), text(video, "pix_fmt"));
    let audio_codec = audio.map(|a| text(a, "codec_name"));
    let audio_in = |codecs: &[&str]| audio_codec.as_deref().is_none_or(|c| codecs.contains(&c));

    let copy_video = codec == "h264" && pixels == "yuv420p";
    let copy_audio = audio_in(&["aac"]);
    let webm = matches!(codec.as_str(), "vp8" | "vp9") && pixels == "yuv420p" && audio_in(&["opus", "vorbis"]);
    let ext = extension(original);
    let format = text(&probe["format"], "format_name");
    let has_format = |name: &str| format.split(',').any(|f| f == name);
    let direct = matches!(ext.as_str(), "mp4" | "m4v") && has_format("mp4") && copy_video && copy_audio
        || ext == "webm" && has_format("webm") && webm;
    let out_ext = if webm { "webm" } else { "mp4" };
    let output = dir.join(format!("video.{out_ext}"));
    let temporary = dir.join(format!("video.partial.{out_ext}"));

    // Hard links need the same NTFS volume; anything else falls back to a copy.
    if direct && std::fs::hard_link(original, &output).is_ok() {
        return Ok(());
    }
    let result = if direct {
        std::fs::copy(original, &temporary).map(|_| ()).map_err(|e| e.to_string())
    } else {
        let status = if webm || (copy_video && copy_audio) { "remuxing" } else { "transcoding" };
        update(id, |job| job.status = status);
        let mut args: Vec<String> = vec!["-map".into(), format!("0:{}", video["index"])];
        if let Some(audio) = audio {
            let codec = if copy_audio || webm { "copy" } else { "aac" };
            args.extend(["-map".into(), format!("0:{}", audio["index"]), "-c:a".into(), codec.into()]);
        }
        let video_args: &[&str] = if copy_video || webm {
            &["-c:v", "copy"]
        } else {
            &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "veryfast", "-crf", "23",
              "-force_key_frames", "expr:gte(t,n_forced*1)"]
        };
        args.extend(video_args.iter().map(|s| s.to_string()));
        if out_ext == "mp4" {
            args.extend(["-movflags".into(), "+faststart".into()]);
        }
        let duration = probe["format"]["duration"].as_str().and_then(|d| d.parse().ok()).unwrap_or(0.0);
        media::convert(original, &args, &temporary, duration, |percent| update(id, |job| job.percent = percent))
    };
    let result = result.and_then(|_| std::fs::rename(&temporary, &output).map_err(|e| e.to_string()));
    let _ = std::fs::remove_file(&temporary);
    result
}

// ---------------------------------------------------------------- subtitles

/// Holds the per-video action slot until the request finishes.
struct Action<'a> {
    id: &'a str,
    recognize: bool,
    cancel: Arc<Cancel>,
}

impl<'a> Action<'a> {
    fn begin(id: &'a str, recognize: bool) -> Option<Self> {
        let mut state = state();
        let ready = state.jobs.get(id).is_some_and(|job| job.status == "ready");
        if !ready || state.actions.contains_key(id) || (recognize && state.recognizing) {
            return None;
        }
        let cancel = Arc::new(Cancel::default());
        state.actions.insert(id.into(), cancel.clone());
        state.recognizing |= recognize;
        Some(Self { id, recognize, cancel })
    }
}

impl Drop for Action<'_> {
    fn drop(&mut self) {
        let mut state = state();
        state.actions.remove(self.id);
        if self.recognize {
            state.recognizing = false;
        }
    }
}

pub fn select_source(id: &str, action: &str) -> Reply {
    let job = find(id).filter(|job| job.status == "ready");
    let Some(original) = job.and_then(|job| job.original) else {
        return Reply::error(404, "无法找到原始视频，请重新选择视频。");
    };
    if action == "cancel" {
        let running = state().actions.get(id).cloned();
        if let Some(cancel) = running {
            cancel.cancel();
        }
        return Reply::Empty(204);
    }
    if !matches!(action, "embedded" | "external" | "recognize") {
        return Reply::error(400, "无效的字幕来源。");
    }
    let Some(slot) = Action::begin(id, action == "recognize") else {
        return Reply::error(409, "已有字幕任务正在处理。");
    };
    let result = store::switch_source(&original, action, &slot.cancel).and_then(|(sentences, source)| {
        write_sentences(&processed_dir().join(id), &sentences)?;
        Ok((sentences, json!(source)))
    });
    match result {
        Ok((sentences, source)) => {
            update(id, |job| {
                job.source = source.clone();
                job.warning = None;
            });
            Reply::Json(200, json!({ "sentences": with_index(&sentences), "source": source, "warning": null }))
        }
        Err(_) if slot.cancel.flag.load(Ordering::SeqCst) => Reply::Empty(204),
        Err(error) => Reply::error(422, error),
    }
}

pub fn edit(id: &str, index: Option<usize>, text: &str) -> Reply {
    let dir = processed_dir().join(id);
    let Some(job) = find(id).filter(|job| job.status == "ready") else {
        return Reply::error(404, "字幕任务不存在");
    };
    let Some(_slot) = Action::begin(id, false) else {
        return Reply::error(409, "字幕正在处理中。");
    };
    let Some(mut sentences) = read_sentences(&dir) else {
        return Reply::error(404, "字幕任务不存在");
    };
    let Some(index) = index.filter(|i| *i < sentences.len() && !text.is_empty()) else {
        return Reply::error(400, "字幕内容无效");
    };
    let result = match &job.original {
        Some(original) => store::edit(original, index, text).map(|edited| sentences = edited),
        None => {
            sentences[index].text = text.into();
            std::fs::write(dir.join("subtitles.edited"), "").map_err(|e| e.to_string())
        }
    };
    match result.and_then(|_| write_sentences(&dir, &sentences)) {
        Ok(()) => Reply::Json(200, json!({ "sentence": with_index(&sentences)[index] })),
        Err(error) => Reply::error(422, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values come from Node: createHash("sha256").update(JSON.stringify([...])).
    #[test]
    fn job_ids_match_node() {
        assert_eq!(win::sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        for (video, size, seconds, nanos, expected) in include!("job_id_cases.in") {
            assert_eq!(job_id(video, size, seconds, nanos), expected, "{video}");
        }
    }

    #[test]
    fn ids() {
        let hash = "a".repeat(64);
        assert!(valid_id(&hash) && valid_id(&format!("{hash}-{hash}")));
        assert!(!valid_id("..") && !valid_id(&"A".repeat(64)) && !valid_id(&format!("{hash}-")));
    }
}
