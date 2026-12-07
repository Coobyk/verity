//! CPU-only local transcription for incoming voice notes.
//!
//! The preferred backend is a pinned sherpa-onnx Linux x86_64 binary plus a
//! multilingual int8 Whisper model, both installed under `models/voice` in the
//! Verity home. A user-supplied command template always wins; `whisper-cli` or
//! OpenAI's `whisper` executable are last-resort fallbacks when sherpa-onnx
//! cannot be installed.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config::Config;
use crate::{Error, Result};

const SHERPA_ARCHIVE_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.3/sherpa-onnx-v2.0.3-linux-x64-static.tar.bz2";
const WHISPER_TINY_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-whisper-tiny.tar.bz2";
const WHISPER_BASE_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-whisper-base.tar.bz2";
const SHERPA_BIN: &str = "sherpa-onnx-offline";
const CONVERTED_WAV: &str = "voice-16k.wav";

/// Serializes the one-time runtime/model installation across concurrent voice notes.
static INSTALL_LOCK: Mutex<()> = Mutex::const_new(());

/// Voice transcription settings mirrored from the user-facing config keys.
#[derive(Debug, Clone)]
pub struct VoiceConfig {
    /// Shell command template. `{input}` is replaced by the converted WAV path;
    /// `{threads}` and `{model}` are also available. Without `{input}`, the path
    /// is appended to the command.
    pub custom_cmd: Option<String>,
    /// Built-in model alias (`tiny`/`base`), a sherpa-onnx Whisper model
    /// directory, or a whisper.cpp/openai-whisper model for fallback backends.
    pub model: Option<String>,
    /// CPU inference threads. Zero is normalized to one.
    pub threads: usize,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().min(6))
            .unwrap_or(2)
            .max(1);
        Self {
            custom_cmd: None,
            model: None,
            threads,
        }
    }
}

/// Resolved local transcription backend.
#[derive(Debug, Clone)]
pub enum Backend {
    Custom {
        template: String,
    },
    Sherpa {
        binary: PathBuf,
        encoder: PathBuf,
        decoder: PathBuf,
        tokens: PathBuf,
    },
    WhisperCli {
        program: PathBuf,
    },
    Whisper {
        program: PathBuf,
    },
}

/// Directory containing the sherpa-onnx runtime and voice models.
pub fn models_dir() -> Result<PathBuf> {
    Ok(Config::home()?.join("models").join("voice"))
}

/// Ensure a transcription backend exists. The default path installs the
/// pinned sherpa-onnx runtime/model once; installation is serialized even if
/// several voice notes arrive together.
pub async fn ensure_ready(cfg: &VoiceConfig) -> Result<Backend> {
    if let Some(template) = cfg
        .custom_cmd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(Backend::Custom {
            template: template.to_string(),
        });
    }

    let _guard = INSTALL_LOCK.lock().await;
    let sherpa_result = if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") {
        ensure_sherpa(cfg).await
    } else {
        Err(Error::Other(
            "automatic sherpa-onnx install currently supports linux x86_64 only".into(),
        ))
    };

    match sherpa_result {
        Ok(backend) => Ok(backend),
        Err(sherpa_error) => {
            tracing::warn!(error = %sherpa_error, "sherpa-onnx voice backend unavailable");
            if let Some(program) = find_on_path("whisper-cli") {
                return Ok(Backend::WhisperCli { program });
            }
            if let Some(program) = find_on_path("whisper") {
                return Ok(Backend::Whisper { program });
            }
            Err(Error::Other(format!(
                "no voice transcription backend: sherpa-onnx install failed ({sherpa_error}); neither whisper-cli nor whisper is on PATH"
            )))
        }
    }
}

/// Transcribe an incoming voice-note file. Supported inputs are `.ogg`,
/// `.oga`, `.opus`, `.mp3`, `.m4a`, and `.wav` (case-insensitive). Every input
/// is first normalized through ffmpeg to 16 kHz mono PCM s16le WAV.
pub async fn transcribe(audio_path: &Path, cfg: &VoiceConfig) -> Result<String> {
    validate_audio_input(audio_path)?;
    let backend = ensure_ready(cfg).await?;
    let tmp = tempfile::tempdir()?;
    let wav = tmp.path().join(CONVERTED_WAV);
    convert_to_wav(audio_path, &wav).await?;

    let text = match backend {
        Backend::Custom { template } => run_custom(&template, &wav, cfg).await?,
        Backend::Sherpa {
            binary,
            encoder,
            decoder,
            tokens,
        } => run_sherpa(&binary, &encoder, &decoder, &tokens, &wav, cfg).await?,
        Backend::WhisperCli { program } => run_whisper_cli(&program, &wav, cfg).await?,
        Backend::Whisper { program } => run_openai_whisper(&program, &wav, cfg, &tmp).await?,
    };
    Ok(text.trim().to_string())
}

/// Extract the transcript from sherpa-onnx output. Current releases print one
/// compact JSON object per input wave on stdout; older/examples-style output
/// may use `Text: ...`. Diagnostics on stderr are scanned as a fallback.
pub fn parse_sherpa_output(stdout: &str, stderr: &str) -> Option<String> {
    for output in [stdout, stderr] {
        for line in output.lines().rev() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('{') {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
                    if let Some(text) = value.get("text").and_then(|v| v.as_str()) {
                        return Some(text.trim().to_string());
                    }
                }
            }
            if let Some(text) = line.strip_prefix("Text:") {
                return Some(text.trim().to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct WhisperFiles {
    encoder: PathBuf,
    decoder: PathBuf,
    tokens: PathBuf,
}

#[derive(Debug, Clone, Copy)]
struct BuiltinModel {
    dir_name: &'static str,
    prefix: &'static str,
    url: &'static str,
}

const TINY_MODEL: BuiltinModel = BuiltinModel {
    dir_name: "sherpa-onnx-whisper-tiny",
    prefix: "tiny",
    url: WHISPER_TINY_URL,
};

const BASE_MODEL: BuiltinModel = BuiltinModel {
    dir_name: "sherpa-onnx-whisper-base",
    prefix: "base",
    url: WHISPER_BASE_URL,
};

async fn ensure_sherpa(cfg: &VoiceConfig) -> Result<Backend> {
    let root = models_dir()?;
    tokio::fs::create_dir_all(&root).await?;
    let binary = ensure_sherpa_binary(&root).await?;
    let model = ensure_model(&root, cfg).await?;
    Ok(Backend::Sherpa {
        binary,
        encoder: model.encoder,
        decoder: model.decoder,
        tokens: model.tokens,
    })
}

async fn ensure_sherpa_binary(root: &Path) -> Result<PathBuf> {
    let bin_dir = root.join("bin");
    tokio::fs::create_dir_all(&bin_dir).await?;
    let target = bin_dir.join(SHERPA_BIN);
    if usable_binary(&target) {
        return Ok(target);
    }

    tracing::info!("downloading sherpa-onnx static linux x86_64 runtime");
    let tmp = tempfile::tempdir_in(root)?;
    let archive = tmp.path().join("sherpa-onnx-runtime.tar.bz2");
    download_file(SHERPA_ARCHIVE_URL, &archive).await?;
    let extracted = tmp.path().join("extract");
    extract_bz2_members(&archive, &extracted, &["*/bin/sherpa-onnx-offline"]).await?;
    let file = extracted.join(SHERPA_BIN);
    if !usable_binary(&file) {
        return Err(Error::Other(
            "sherpa-onnx archive did not contain a usable sherpa-onnx-offline binary".into(),
        ));
    }
    install_file(&file, &target).await?;
    Ok(target)
}

async fn ensure_model(root: &Path, cfg: &VoiceConfig) -> Result<WhisperFiles> {
    let configured = cfg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(name) = configured {
        let as_path = Path::new(name);
        if as_path.is_dir() {
            return scan_whisper_model(as_path);
        }
        if !as_path.is_absolute() && !(name.contains('/') || name.contains('\\')) {
            let under_root = root.join(name);
            if under_root.is_dir() {
                return scan_whisper_model(&under_root);
            }
        }
        if let Some(spec) = builtin_model(name) {
            return ensure_builtin_model(root, spec).await;
        }
        return Err(Error::Other(format!(
            "unknown sherpa-onnx whisper model '{name}'; use tiny, base, or a model directory"
        )));
    }
    ensure_builtin_model(root, TINY_MODEL).await
}

fn builtin_model(name: &str) -> Option<BuiltinModel> {
    match name.to_ascii_lowercase().as_str() {
        "tiny" | "whisper-tiny" | "sherpa-onnx-whisper-tiny" => Some(TINY_MODEL),
        "base" | "whisper-base" | "sherpa-onnx-whisper-base" => Some(BASE_MODEL),
        _ => None,
    }
}

async fn ensure_builtin_model(root: &Path, spec: BuiltinModel) -> Result<WhisperFiles> {
    let dir = root.join(spec.dir_name);
    tokio::fs::create_dir_all(&dir).await?;
    let target = builtin_whisper_files(&dir, spec.prefix);
    if whisper_files_complete(&target) {
        return Ok(target);
    }

    tracing::info!(
        model = spec.dir_name,
        "downloading sherpa-onnx int8 whisper model"
    );
    let tmp = tempfile::tempdir_in(root)?;
    let archive = tmp.path().join(format!("{}.tar.bz2", spec.dir_name));
    download_file(spec.url, &archive).await?;
    let extracted = tmp.path().join("extract");
    let encoder = format!("*/{}-encoder.int8.onnx", spec.prefix);
    let decoder = format!("*/{}-decoder.int8.onnx", spec.prefix);
    let tokens = format!("*/{}-tokens.txt", spec.prefix);
    extract_bz2_members(
        &archive,
        &extracted,
        &[encoder.as_str(), decoder.as_str(), tokens.as_str()],
    )
    .await?;

    for name in [
        format!("{}-encoder.int8.onnx", spec.prefix),
        format!("{}-decoder.int8.onnx", spec.prefix),
        format!("{}-tokens.txt", spec.prefix),
    ] {
        install_file(&extracted.join(&name), &dir.join(&name)).await?;
    }

    let target = builtin_whisper_files(&dir, spec.prefix);
    if whisper_files_complete(&target) {
        Ok(target)
    } else {
        Err(Error::Other(format!(
            "model archive {} did not provide the complete int8 whisper file set",
            spec.dir_name
        )))
    }
}

fn builtin_whisper_files(dir: &Path, prefix: &str) -> WhisperFiles {
    WhisperFiles {
        encoder: dir.join(format!("{prefix}-encoder.int8.onnx")),
        decoder: dir.join(format!("{prefix}-decoder.int8.onnx")),
        tokens: dir.join(format!("{prefix}-tokens.txt")),
    }
}

fn scan_whisper_model(dir: &Path) -> Result<WhisperFiles> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            names.push(entry.file_name().to_string_lossy().to_string());
        }
    }
    names.sort();
    for encoder in names
        .iter()
        .filter(|n| n.ends_with("-encoder.int8.onnx"))
        .cloned()
    {
        let prefix = encoder.trim_end_matches("-encoder.int8.onnx");
        let decoder = format!("{prefix}-decoder.int8.onnx");
        let tokens = format!("{prefix}-tokens.txt");
        if names.contains(&decoder) && names.contains(&tokens) {
            let files = WhisperFiles {
                encoder: dir.join(encoder),
                decoder: dir.join(decoder),
                tokens: dir.join(tokens),
            };
            if whisper_files_complete(&files) {
                return Ok(files);
            }
        }
    }
    Err(Error::Other(format!(
        "{} is not a complete sherpa-onnx int8 whisper model directory",
        dir.display()
    )))
}

fn whisper_files_complete(files: &WhisperFiles) -> bool {
    [&files.encoder, &files.decoder, &files.tokens]
        .iter()
        .all(|p| p.is_file() && p.metadata().map(|m| m.len() > 0).unwrap_or(false))
}

fn usable_binary(path: &Path) -> bool {
    if !path.is_file()
        || path
            .metadata()
            .map(|m| m.len() < 1024 * 1024)
            .unwrap_or(true)
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    true
}

async fn install_file(from: &Path, to: &Path) -> Result<()> {
    if !from.is_file() {
        return Err(Error::Other(format!(
            "expected extracted file {} is missing",
            from.display()
        )));
    }
    if let Some(parent) = to.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let part = to.with_extension("part");
    tokio::fs::copy(from, &part).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if to.extension().and_then(|s| s.to_str()) == Some("onnx")
            || to.extension().and_then(|s| s.to_str()) == Some("txt")
        {
            0o644
        } else {
            0o755
        };
        let _ = std::fs::set_permissions(&part, std::fs::Permissions::from_mode(mode));
    }
    tokio::fs::rename(&part, to).await?;
    Ok(())
}

async fn download_file(url: &str, dest: &Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent("verity-voice/0.1")
        .connect_timeout(Duration::from_secs(20))
        .build()?;
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut file = tokio::fs::File::create(dest).await?;
    let mut bytes = 0_u64;
    while let Some(chunk) = response.chunk().await? {
        bytes += chunk.len() as u64;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    if bytes == 0 {
        return Err(Error::Other(format!("downloaded empty archive from {url}")));
    }
    Ok(())
}

async fn extract_bz2_members(archive: &Path, dest: &Path, patterns: &[&str]) -> Result<()> {
    tokio::fs::create_dir_all(dest).await?;
    let mut errors = Vec::new();

    let mut tar = Command::new("tar");
    tar.arg("-xjf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .arg("--wildcards")
        .arg("--transform=s,.*/,,");
    for pattern in patterns {
        tar.arg(pattern);
    }
    match tar.output().await {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(output) => errors.push(process_error("tar", &output).to_string()),
        Err(e) => errors.push(format!("tar spawn failed: {e}")),
    }

    match extract_with_python(archive, dest, patterns).await {
        Ok(()) => return Ok(()),
        Err(e) => errors.push(e.to_string()),
    }

    match extract_with_7z(archive, dest, patterns).await {
        Ok(()) => return Ok(()),
        Err(e) => errors.push(e.to_string()),
    }

    Err(Error::Other(format!(
        "could not extract {}: {}",
        archive.display(),
        errors.join("; ")
    )))
}

async fn extract_with_python(archive: &Path, dest: &Path, patterns: &[&str]) -> Result<()> {
    const SCRIPT: &str = r#"
import fnmatch
import os
import shutil
import sys
import tarfile

archive, dest = sys.argv[1], sys.argv[2]
os.makedirs(dest, exist_ok=True)
patterns = sys.argv[3:]
count = 0
with tarfile.open(archive, "r:bz2") as tf:
    for member in tf:
        if not member.isfile() or not any(fnmatch.fnmatch(member.name, p) for p in patterns):
            continue
        base = os.path.basename(member.name)
        if not base:
            continue
        out = os.path.join(dest, base)
        source = tf.extractfile(member)
        if source is None:
            continue
        with source, open(out, "wb") as target:
            shutil.copyfileobj(source, target)
        os.chmod(out, member.mode & 0o777)
        count += 1
if count == 0:
    raise SystemExit("no archive members matched")
"#;
    let mut cmd = Command::new("python3");
    cmd.arg("-c").arg(SCRIPT).arg(archive).arg(dest);
    for pattern in patterns {
        cmd.arg(pattern);
    }
    let output = cmd
        .output()
        .await
        .map_err(|e| Error::Other(format!("python3 extraction fallback spawn failed: {e}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(process_error("python3 tarfile extraction", &output))
    }
}

async fn extract_with_7z(archive: &Path, dest: &Path, patterns: &[&str]) -> Result<()> {
    let quoted_patterns = patterns
        .iter()
        .map(|p| shell_quote(p))
        .collect::<Vec<_>>()
        .join(" ");
    let script = format!(
        "7z x -so {} 2>/dev/null | tar -xf - -C {} --wildcards --transform='s,.*/,,' {}",
        shell_quote(&path_string(archive)?),
        shell_quote(&path_string(dest)?),
        quoted_patterns
    );
    let output = Command::new("sh")
        .arg("-c")
        .arg(script)
        .output()
        .await
        .map_err(|e| Error::Other(format!("7z extraction fallback spawn failed: {e}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(process_error("7z/tar extraction", &output))
    }
}

fn validate_audio_input(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Err(Error::Other(format!(
            "voice audio input {} does not exist",
            path.display()
        )));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "ogg" | "oga" | "opus" | "mp3" | "m4a" | "wav") {
        Ok(())
    } else {
        Err(Error::Other(format!(
            "unsupported voice audio extension '{ext}' (expected .ogg/.oga/.opus/.mp3/.m4a/.wav)"
        )))
    }
}

async fn convert_to_wav(input: &Path, output_path: &Path) -> Result<()> {
    let ffmpeg = std::env::var("VERITY_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
    let output = Command::new(&ffmpeg)
        .arg("-nostdin")
        .arg("-v")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(input)
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg("16000")
        .arg("-sample_fmt")
        .arg("s16")
        .arg("-c:a")
        .arg("pcm_s16le")
        .arg(output_path)
        .output()
        .await
        .map_err(|e| Error::Other(format!("failed to spawn ffmpeg: {e}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(process_error("ffmpeg audio conversion", &output))
    }
}

async fn run_sherpa(
    binary: &Path,
    encoder: &Path,
    decoder: &Path,
    tokens: &Path,
    wav: &Path,
    cfg: &VoiceConfig,
) -> Result<String> {
    let threads = cfg.threads.max(1);
    let output = Command::new(binary)
        .arg("--model-type=whisper")
        .arg(format!("--whisper-encoder={}", encoder.display()))
        .arg(format!("--whisper-decoder={}", decoder.display()))
        .arg(format!("--tokens={}", tokens.display()))
        .arg("--whisper-task=transcribe")
        .arg(format!("--num-threads={threads}"))
        .arg(wav)
        .output()
        .await
        .map_err(|e| Error::Other(format!("failed to spawn sherpa-onnx-offline: {e}")))?;
    if !output.status.success() {
        return Err(process_error("sherpa-onnx-offline", &output));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    parse_sherpa_output(&stdout, &stderr).ok_or_else(|| {
        Error::Other(format!(
            "sherpa-onnx-offline produced no transcript JSON: {}",
            tail(&stdout, 300)
        ))
    })
}

async fn run_custom(template: &str, wav: &Path, cfg: &VoiceConfig) -> Result<String> {
    let command = render_custom_command(template, wav, cfg)?;
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .output()
        .await
        .map_err(|e| Error::Other(format!("failed to spawn custom voice command: {e}")))?;
    if !output.status.success() {
        return Err(process_error("custom voice command", &output));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if let Some(text) = parse_sherpa_output(&stdout, &stderr) {
        return Ok(text);
    }
    if !stdout.trim().is_empty() {
        Ok(stdout.trim().to_string())
    } else {
        Ok(stderr.trim().to_string())
    }
}

async fn run_whisper_cli(program: &Path, wav: &Path, cfg: &VoiceConfig) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.arg("-t")
        .arg(cfg.threads.max(1).to_string())
        .arg("-f")
        .arg(wav)
        .arg("--no-timestamps")
        .arg("--no-prints");
    if let Some(model) = whisper_model_path(cfg) {
        cmd.arg("-m").arg(model);
    } else if let Ok(model) = std::env::var("WHISPER_MODEL") {
        if !model.trim().is_empty() {
            cmd.arg("-m").arg(model);
        }
    }
    let output = cmd
        .output()
        .await
        .map_err(|e| Error::Other(format!("failed to spawn whisper-cli: {e}")))?;
    if !output.status.success() {
        return Err(process_error("whisper-cli", &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn run_openai_whisper(
    program: &Path,
    wav: &Path,
    cfg: &VoiceConfig,
    tmp: &TempDir,
) -> Result<String> {
    let out_dir = tmp.path().join("whisper-out");
    tokio::fs::create_dir_all(&out_dir).await?;
    let model = cfg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tiny");
    let output = Command::new(program)
        .arg(wav)
        .arg("--model")
        .arg(model)
        .arg("--output_format")
        .arg("txt")
        .arg("--output_dir")
        .arg(&out_dir)
        .arg("--verbose")
        .arg("False")
        .output()
        .await
        .map_err(|e| Error::Other(format!("failed to spawn whisper: {e}")))?;
    if !output.status.success() {
        return Err(process_error("whisper", &output));
    }
    let txt = out_dir.join(format!(
        "{}.txt",
        Path::new(CONVERTED_WAV)
            .file_stem()
            .unwrap()
            .to_string_lossy()
    ));
    Ok(tokio::fs::read_to_string(&txt).await?.trim().to_string())
}

fn whisper_model_path(cfg: &VoiceConfig) -> Option<&str> {
    let model = cfg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    (model.ends_with(".bin") || Path::new(model).is_file()).then_some(model)
}

fn render_custom_command(template: &str, wav: &Path, cfg: &VoiceConfig) -> Result<String> {
    let input = path_string(wav)?;
    let quoted_input = shell_quote(&input);
    let had_input = template.contains("{input}");
    let model = cfg.model.as_deref().unwrap_or("");
    let mut rendered = template
        .replace("{input}", &quoted_input)
        .replace("{threads}", &cfg.threads.max(1).to_string())
        .replace("{model}", &shell_quote(model));
    if !had_input {
        if !rendered
            .chars()
            .last()
            .map(|c| c.is_whitespace())
            .unwrap_or(false)
        {
            rendered.push(' ');
        }
        rendered.push_str(&quoted_input);
    }
    Ok(rendered)
}

fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| Error::Other(format!("path {} is not valid UTF-8", path.display())))
}

fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".into();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(program);
        if candidate.is_file() && is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

fn process_error(name: &str, output: &Output) -> Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.as_ref()
    } else {
        stderr.as_ref()
    };
    Error::Other(format!(
        "{name} failed with {}: {}",
        output.status,
        tail(detail, 500)
    ))
}

fn tail(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    trimmed.chars().skip(count - max_chars).collect::<String>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_has_threads() {
        let cfg = VoiceConfig::default();
        assert!(cfg.threads >= 1);
        assert!(cfg.threads <= 6);
        assert!(cfg.custom_cmd.is_none());
        assert!(cfg.model.is_none());
    }

    #[test]
    fn models_dir_is_under_verity_home() {
        let home = Config::home().unwrap();
        assert_eq!(models_dir().unwrap(), home.join("models").join("voice"));
    }

    #[test]
    fn parses_compact_sherpa_json() {
        let stdout = r#"{"lang": "en", "text": "Hello there, friend.", "tokens":[]}"#;
        assert_eq!(
            parse_sherpa_output(stdout, "").as_deref(),
            Some("Hello there, friend.")
        );
    }

    #[test]
    fn parses_last_json_line_and_ignores_noise() {
        let stdout = "not json\n{\"text\":\"first\"}\nstill not json\n{\"lang\":\"de\",\"text\":\"zweite Zeile\"}\n";
        assert_eq!(
            parse_sherpa_output(stdout, "").as_deref(),
            Some("zweite Zeile")
        );
    }

    #[test]
    fn parses_text_line_and_stderr_fallback() {
        assert_eq!(
            parse_sherpa_output("", "log\nText: fallback text\n").as_deref(),
            Some("fallback text")
        );
    }

    #[test]
    fn empty_json_text_is_still_a_result() {
        assert_eq!(
            parse_sherpa_output("{\"text\":\"\"}", ""),
            Some(String::new())
        );
    }

    #[test]
    fn parse_rejects_missing_text() {
        assert_eq!(parse_sherpa_output("{\"lang\":\"en\"}", "plain logs"), None);
    }

    #[test]
    fn parse_handles_unicode_escapes() {
        let stdout = "{\"text\":\"héllo\\nworld\"}";
        assert_eq!(
            parse_sherpa_output(stdout, "").as_deref(),
            Some("héllo\nworld")
        );
    }

    #[test]
    fn accepts_supported_extensions_case_insensitively() {
        for name in ["a.ogg", "a.oga", "a.opus", "a.mp3", "a.m4a", "a.WAV"] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            validate_audio_input(&path).unwrap();
        }
    }

    #[test]
    fn rejects_unsupported_or_missing_audio() {
        assert!(validate_audio_input(Path::new("missing.ogg")).is_err());
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.txt");
        std::fs::write(&path, b"x").unwrap();
        let err = validate_audio_input(&path).unwrap_err().to_string();
        assert!(err.contains("unsupported voice audio extension"));
    }

    #[test]
    fn shell_quote_rounds_single_quotes() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn custom_command_substitutes_placeholders() {
        let cfg = VoiceConfig {
            custom_cmd: None,
            model: Some("small-model".into()),
            threads: 4,
        };
        let rendered = render_custom_command(
            "whisper-cli -m {model} -t {threads} -f {input}",
            Path::new("/tmp/a file.wav"),
            &cfg,
        )
        .unwrap();
        assert_eq!(
            rendered,
            "whisper-cli -m 'small-model' -t 4 -f '/tmp/a file.wav'"
        );
    }

    #[test]
    fn custom_command_appends_input_without_placeholder() {
        let cfg = VoiceConfig {
            custom_cmd: None,
            model: None,
            threads: 0,
        };
        let rendered =
            render_custom_command("transcribe --fast", Path::new("/tmp/x.wav"), &cfg).unwrap();
        assert_eq!(rendered, "transcribe --fast '/tmp/x.wav'");
    }

    #[test]
    fn builtin_aliases_are_recognized() {
        assert_eq!(builtin_model("tiny").unwrap().prefix, "tiny");
        assert_eq!(
            builtin_model("sherpa-onnx-whisper-base").unwrap().prefix,
            "base"
        );
        assert!(builtin_model("medium").is_none());
    }

    #[test]
    fn scans_custom_whisper_model_directory() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["x-encoder.int8.onnx", "x-decoder.int8.onnx", "x-tokens.txt"] {
            std::fs::write(tmp.path().join(name), b"x").unwrap();
        }
        let files = scan_whisper_model(tmp.path()).unwrap();
        assert!(files.encoder.ends_with("x-encoder.int8.onnx"));
        assert!(files.decoder.ends_with("x-decoder.int8.onnx"));
        assert!(files.tokens.ends_with("x-tokens.txt"));
    }

    #[test]
    fn scan_rejects_incomplete_model_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("x-encoder.int8.onnx"), b"x").unwrap();
        assert!(scan_whisper_model(tmp.path()).is_err());
    }

    #[test]
    fn whisper_model_path_only_accepts_file_like_models() {
        let mut cfg = VoiceConfig::default();
        cfg.model = Some("tiny".into());
        assert_eq!(whisper_model_path(&cfg), None);
        cfg.model = Some("/tmp/ggml-base.bin".into());
        assert_eq!(whisper_model_path(&cfg), Some("/tmp/ggml-base.bin"));
    }

    #[test]
    fn tail_bounds_process_output() {
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail(" abc ", 10), "abc");
    }

    #[tokio::test]
    async fn python_extractor_flattens_matching_members() {
        if Command::new("python3")
            .arg("--version")
            .output()
            .await
            .is_err()
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("test.tar.bz2");
        let script = r#"
import io, sys, tarfile
with tarfile.open(sys.argv[1], "w:bz2") as t:
    data = b"payload"
    info = tarfile.TarInfo("root/bin/payload.bin")
    info.size = len(data)
    info.mode = 0o755
    t.addfile(info, io.BytesIO(data))
"#;
        let out = Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(&archive)
            .output()
            .await
            .unwrap();
        assert!(out.status.success());
        let dest = tmp.path().join("out");
        extract_with_python(&archive, &dest, &["*/bin/payload.bin"])
            .await
            .unwrap();
        assert_eq!(std::fs::read(dest.join("payload.bin")).unwrap(), b"payload");
    }
}
