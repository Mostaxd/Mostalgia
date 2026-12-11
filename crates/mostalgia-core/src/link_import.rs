//! Importing a video by its link (YouTube, and the other sites yt-dlp
//! knows): yt-dlp downloads its sound into a scratch folder, then it is
//! imported like a file (see `media_import`) and the scratch folder goes.
//!
//! yt-dlp is fetched on first use from its GitHub releases (the
//! self-contained build for this system, no Python needed) into the data
//! directory's `tools/`, and fetched again when it is a week old: sites
//! change often and an old yt-dlp stops working. Without a network that
//! reaches GitHub, a yt-dlp in PATH is used instead.
//!
//! The audio-only M4A (AAC) stream is preferred, which decodes without
//! ffmpeg; other formats go through ffmpeg like any import.
//!
//! When YouTube asks to "sign in to confirm you're not a bot" (it does for
//! connections it doesn't trust), the download is tried again with the
//! YouTube sign-in of a browser on this computer (yt-dlp's
//! `--cookies-from-browser`; yt-dlp reads the cookies locally and sends
//! them only to the video's site). Which browser, or none, is a setting.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};

use crate::i18n::tr;

const RELEASES: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/";
/// A managed yt-dlp older than this is fetched again before use.
const REFRESH_AFTER: Duration = Duration::from_secs(7 * 24 * 3600);
/// …and older than this before trying again after a refused download
/// (sites change; a new yt-dlp often gets through again).
const REFRESH_ON_ERROR_AFTER: Duration = Duration::from_secs(24 * 3600);

/// Browsers whose sign-in yt-dlp can use (its name for them, shown name),
/// in the order "automatic" tries them: Firefox first, as Chromium-based
/// browsers on Windows lock their cookies while they run.
pub const BROWSERS: &[(&str, &str)] = &[
    ("firefox", "Firefox"),
    ("chrome", "Chrome"),
    ("brave", "Brave"),
    ("edge", "Edge"),
    ("chromium", "Chromium"),
    ("vivaldi", "Vivaldi"),
    ("opera", "Opera"),
    ("safari", "Safari"),
];

/// The setting's value for "try the browsers found on this computer".
pub const AUTO_BROWSER: &str = "auto";
/// The setting's value for "never use a browser's sign-in".
pub const NO_BROWSER: &str = "off";

/// `s` as a link to import (`https://` added when it was left out), or
/// `None` when it isn't one.
pub fn normalize(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return None;
    }
    let url = if s.starts_with("http://") || s.starts_with("https://") { s.to_string() } else { format!("https://{s}") };
    let host = url.split("://").nth(1)?.split(['/', '?', '#']).next()?;
    (host.contains('.') && !host.starts_with('.') && !host.ends_with('.')).then_some(url)
}

/// Stages of a link import, for progress displays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stage {
    /// Fetching yt-dlp itself (first use, or a weekly refresh).
    Tool(Option<f32>),
    /// Downloading the video's sound.
    Downloading(Option<f32>),
    /// The site asked for a sign-in; trying again with this browser's
    /// (its shown name).
    SigningIn(&'static str),
    /// Then the file import.
    Import(crate::media_import::Stage),
}

/// The release asset for this system.
fn asset() -> Option<&'static str> {
    if cfg!(target_os = "windows") {
        Some(if cfg!(target_arch = "aarch64") { "yt-dlp_arm64.exe" } else { "yt-dlp.exe" })
    } else if cfg!(target_os = "macos") {
        Some("yt-dlp_macos")
    } else if cfg!(target_os = "linux") {
        match std::env::consts::ARCH {
            "x86_64" => Some("yt-dlp_linux"),
            "aarch64" => Some("yt-dlp_linux_aarch64"),
            _ => None,
        }
    } else {
        None
    }
}

/// Where the fetched yt-dlp lives.
fn managed_path() -> PathBuf {
    crate::paths::data_dir().join("tools").join(if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" })
}

fn works(program: &Path) -> bool {
    crate::media_import::quiet_command(program).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// A yt-dlp to run: the managed one (fetched or refreshed as needed),
/// else one in PATH.
fn ensure_tool(progress: &dyn Fn(Stage)) -> Result<PathBuf> {
    let managed = managed_path();
    let stale = managed
        .metadata()
        .and_then(|m| m.modified())
        .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > REFRESH_AFTER)
        .unwrap_or(true);
    if !stale && works(&managed) {
        return Ok(managed);
    }
    let fetched = fetch_tool(&managed, progress);
    if fetched.is_ok() && works(&managed) {
        return Ok(managed);
    }
    // An older managed copy still beats nothing.
    if managed.exists() && works(&managed) {
        return Ok(managed);
    }
    let in_path = crate::media_import::tool_path("yt-dlp");
    if works(&in_path) {
        return Ok(in_path);
    }
    match fetched {
        Err(e) => Err(e.context(tr("yt-dlp ließ sich nicht herunterladen"))),
        Ok(()) => bail!("{}", tr("Das heruntergeladene yt-dlp startet nicht")),
    }
}

fn fetch_tool(dest: &Path, progress: &dyn Fn(Stage)) -> Result<()> {
    let Some(asset) = asset() else { bail!("{}", tr("Für dieses System gibt es kein fertiges yt-dlp – bitte yt-dlp installieren")) };
    progress(Stage::Tool(None));
    std::fs::create_dir_all(dest.parent().context("tools folder")?)?;
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(None)
        .user_agent(concat!("Mostalgia/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let mut response = client.get(format!("{RELEASES}{asset}")).send()?;
    if !response.status().is_success() {
        bail!("HTTP {}", response.status());
    }
    let total = response.content_length().filter(|&l| l > 0);
    let part = dest.with_extension("part");
    let mut file = std::fs::File::create(&part)?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0u64;
    let mut last = std::time::Instant::now();
    loop {
        let n = response.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        got += n as u64;
        if last.elapsed() >= Duration::from_millis(200) {
            last = std::time::Instant::now();
            progress(Stage::Tool(total.map(|t| (got as f64 / t as f64).min(1.0) as f32)));
        }
    }
    file.sync_all()?;
    drop(file);
    if let Some(t) = total {
        anyhow::ensure!(got == t, "{got} of {t} bytes");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755))?;
    }
    // Windows can't replace a file that is running; nothing runs it now.
    let _ = std::fs::remove_file(dest);
    std::fs::rename(&part, dest)?;
    Ok(())
}

/// What a download brought back.
struct Downloaded {
    file: PathBuf,
    title: String,
}

/// Downloads `url`'s sound into `dir` with `tool`, with the sign-in of
/// `browser` (yt-dlp's name for it) when given.
fn download(tool: &Path, url: &str, dir: &Path, browser: Option<&str>, progress: &dyn Fn(Stage)) -> Result<Downloaded> {
    progress(Stage::Downloading(None));
    let mut command = crate::media_import::quiet_command(tool);
    if let Some(b) = browser {
        command.args(["--cookies-from-browser", b]);
    }
    let mut child = command
        .env("PYTHONIOENCODING", "utf-8")
        .args(["--no-playlist", "--playlist-items", "1", "--no-mtime", "--no-warnings", "--newline", "--encoding", "utf-8"])
        .args(["-f", "bestaudio[ext=m4a]/bestaudio[acodec^=mp4a]/bestaudio/best"])
        .args(["--no-simulate", "--progress"])
        .args(["--progress-template", "download:MOSTALGIA_PROGRESS %(progress.downloaded_bytes)s %(progress.total_bytes,progress.total_bytes_estimate)s"])
        .args(["--print", "MOSTALGIA_TITLE %(title)s"])
        .arg("-o")
        .arg(dir.join("audio.%(ext)s"))
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(tr("yt-dlp lässt sich nicht starten"))?;
    let stderr = child.stderr.take().context("yt-dlp errors")?;
    let errors = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s
    });
    let mut title = String::new();
    let mut last = std::time::Instant::now();
    for line in BufReader::new(child.stdout.take().context("yt-dlp output")?).split(b'\n') {
        let line = String::from_utf8_lossy(&line?).trim().to_string();
        if let Some(t) = line.strip_prefix("MOSTALGIA_TITLE ") {
            title = t.trim().to_string();
        } else if let Some(p) = line.strip_prefix("MOSTALGIA_PROGRESS ") {
            if last.elapsed() >= Duration::from_millis(200) {
                last = std::time::Instant::now();
                progress(Stage::Downloading(parse_progress(p)));
            }
        }
    }
    let status = child.wait()?;
    let errors = errors.join().unwrap_or_default();
    if !status.success() {
        let reason = errors.lines().rev().find(|l| l.contains("ERROR")).or_else(|| errors.lines().rev().find(|l| !l.trim().is_empty())).unwrap_or("").trim();
        let reason = reason.strip_prefix("ERROR:").unwrap_or(reason).trim();
        // Without yt-dlp's "please report this issue …" tail.
        let reason = reason.split("; please report").next().unwrap_or(reason).trim();
        bail!("yt-dlp: {}", if reason.is_empty() { status.to_string() } else { reason.to_string() });
    }
    let file = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.file_stem().is_some_and(|s| s == "audio") && !p.extension().is_some_and(|e| e == "part" || e == "ytdl"))
        .context(tr("yt-dlp hat keine Datei geliefert"))?;
    if title.is_empty() || title == "NA" {
        title = tr("Video").to_string();
    }
    Ok(Downloaded { file, title })
}

/// The site refused the download until someone signs in (YouTube's bot
/// check, age-restricted or members-only videos).
pub fn needs_sign_in(error: &str) -> bool {
    let e = error.to_lowercase();
    ["sign in to confirm", "--cookies-from-browser", "use --cookies", "confirm your age", "members-only", "login required", "requires authentication"]
        .iter()
        .any(|p| e.contains(p))
}

/// Folders where `browser` keeps its profiles on this system.
fn profile_dirs(browser: &str) -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    let mut v: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        let roaming = dirs::data_dir().unwrap_or_default();
        let local = dirs::data_local_dir().unwrap_or_default();
        match browser {
            "firefox" => v.push(roaming.join("Mozilla").join("Firefox")),
            "chrome" => v.push(local.join("Google").join("Chrome").join("User Data")),
            "brave" => v.push(local.join("BraveSoftware").join("Brave-Browser").join("User Data")),
            "edge" => v.push(local.join("Microsoft").join("Edge").join("User Data")),
            "chromium" => v.push(local.join("Chromium").join("User Data")),
            "vivaldi" => v.push(local.join("Vivaldi").join("User Data")),
            "opera" => v.push(roaming.join("Opera Software").join("Opera Stable")),
            _ => {}
        }
    } else if cfg!(target_os = "macos") {
        let support = home.join("Library").join("Application Support");
        match browser {
            "firefox" => v.push(support.join("Firefox")),
            "chrome" => v.push(support.join("Google").join("Chrome")),
            "brave" => v.push(support.join("BraveSoftware").join("Brave-Browser")),
            "edge" => v.push(support.join("Microsoft Edge")),
            "chromium" => v.push(support.join("Chromium")),
            "vivaldi" => v.push(support.join("Vivaldi")),
            "opera" => v.push(support.join("com.operasoftware.Opera")),
            "safari" => v.push(home.join("Library").join("Cookies")),
            _ => {}
        }
    } else {
        let config = home.join(".config");
        match browser {
            "firefox" => v.extend([
                home.join(".mozilla").join("firefox"),
                home.join("snap").join("firefox").join("common").join(".mozilla").join("firefox"),
                home.join(".var").join("app").join("org.mozilla.firefox").join(".mozilla").join("firefox"),
            ]),
            "chrome" => v.push(config.join("google-chrome")),
            "brave" => v.push(config.join("BraveSoftware").join("Brave-Browser")),
            "edge" => v.push(config.join("microsoft-edge")),
            "chromium" => v.extend([config.join("chromium"), home.join("snap").join("chromium").join("common").join("chromium")]),
            "vivaldi" => v.push(config.join("vivaldi")),
            "opera" => v.push(config.join("opera")),
            _ => {}
        }
    }
    v
}

/// The browsers that have a profile on this computer, in [`BROWSERS`] order.
pub fn installed_browsers() -> Vec<&'static str> {
    BROWSERS.iter().map(|(b, _)| *b).filter(|b| profile_dirs(b).iter().any(|d| d.is_dir())).collect()
}

/// A browser's shown name.
pub fn browser_name(browser: &str) -> &'static str {
    BROWSERS.iter().find(|(b, _)| *b == browser).map_or("?", |(_, n)| *n)
}

/// The browsers to try for `setting` ("auto", "off" or a browser).
fn browsers_to_try(setting: &str) -> Vec<&'static str> {
    match setting {
        NO_BROWSER => Vec::new(),
        AUTO_BROWSER | "" => installed_browsers(),
        b => BROWSERS.iter().map(|(n, _)| *n).filter(|n| *n == b).collect(),
    }
}

/// After the site asked for a sign-in: a fresher yt-dlp first (a day-old
/// one often gets through again), then each browser's sign-in in turn.
fn download_signed_in(tool: &Path, url: &str, dir: &Path, setting: &str, refused: anyhow::Error, progress: &dyn Fn(Stage)) -> Result<Downloaded> {
    let managed = managed_path();
    if tool == managed {
        let old = managed
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > REFRESH_ON_ERROR_AFTER)
            .unwrap_or(false);
        if old && fetch_tool(&managed, progress).is_ok() && works(&managed) {
            match download(tool, url, dir, None, progress) {
                Ok(got) => return Ok(got),
                Err(e) if !needs_sign_in(&format!("{e:#}")) => return Err(e),
                Err(_) => {}
            }
        }
    }
    let browsers = browsers_to_try(setting);
    let mut tried: Vec<&str> = Vec::new();
    for browser in &browsers {
        progress(Stage::SigningIn(browser_name(browser)));
        match download(tool, url, dir, Some(browser), progress) {
            Ok(got) => return Ok(got),
            Err(e) => {
                eprintln!("[mostalgia] {url} with {browser}'s sign-in: {e:#}");
                tried.push(browser_name(browser));
            }
        }
    }
    let reason = format!("{refused:#}");
    let hint = if setting == NO_BROWSER {
        crate::i18n::tr("Erlaube unter Einstellungen → Speicher → Video-Links, die YouTube-Anmeldung eines Browsers zu nutzen.").to_string()
    } else if tried.is_empty() {
        crate::i18n::tr("Melde dich in Firefox, Chrome oder einem anderen Browser bei YouTube an und versuche es noch einmal.").to_string()
    } else {
        let mut hint = crate::i18n::trf("Mit der Anmeldung aus {} ging es auch nicht. Melde dich dort bei YouTube an und versuche es noch einmal.", &[&tried.join(", ")]);
        if cfg!(windows) {
            hint.push(' ');
            hint.push_str(crate::i18n::tr("Unter Windows klappt Firefox am besten; Chrome und Edge sperren ihre Anmeldedaten, solange sie laufen."));
        }
        hint
    };
    bail!("{reason}\n\n{}\n{hint}", crate::i18n::tr("YouTube will eine Anmeldung, um zu prüfen, dass kein Bot lädt."))
}

/// "1048576 4194304" (bytes so far, in all; "NA" when unknown) → 0.25.
fn parse_progress(s: &str) -> Option<f32> {
    let mut parts = s.split_whitespace().map(|p| p.parse::<f64>().ok());
    let (done, total) = (parts.next()??, parts.next()??);
    (total > 0.0).then(|| (done / total).clamp(0.0, 1.0) as f32)
}

/// Imports the video at `url` as a meeting started at `started_at`:
/// downloads its sound, then imports it like a file (see
/// `media_import::import`) under the video's title, with the engine
/// `engine` makes (only once the download worked). When the site asks for
/// a sign-in, the browsers `browser` names are tried ("auto", "off" or
/// one browser; see [`BROWSERS`]). Returns what was saved and that title.
#[allow(clippy::too_many_arguments)]
pub fn import(
    url: &str,
    browser: &str,
    started_at: DateTime<Local>,
    engine: impl FnOnce() -> Result<crate::transcribe::Engine>,
    opts: &crate::finalize::FinalPassOptions,
    language: &str,
    progress: &(dyn Fn(Stage) + Sync),
) -> Result<(crate::finalize::Saved, String)> {
    let tool = ensure_tool(progress)?;
    let scratch = crate::paths::data_dir().join("downloads").join(format!("link-{}-{}", std::process::id(), Local::now().timestamp_millis()));
    std::fs::create_dir_all(&scratch).with_context(|| format!("creating {}", scratch.display()))?;
    let result = (|| {
        let got = match download(&tool, url, &scratch, None, progress) {
            Ok(got) => got,
            Err(e) if needs_sign_in(&format!("{e:#}")) => download_signed_in(&tool, url, &scratch, browser, e, progress)?,
            Err(e) => return Err(e),
        };
        let mut engine = engine()?;
        let saved = crate::media_import::import(&got.file, &got.title, started_at, &mut engine, opts, language, &|s| progress(Stage::Import(s)))?;
        Ok((saved, got.title))
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// The languages picked for an import applied to `config`: none keeps its
/// settings, one is transcribed in that language, several are detected
/// among themselves (auto, limited to those).
pub fn apply_languages(config: &mut crate::config::Config, picked: &[String]) {
    match picked {
        [] => {}
        [one] => config.language = one.clone(),
        many => {
            config.language = "auto".into();
            config.meeting_languages = many.to_vec();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links() {
        assert_eq!(normalize(" https://www.youtube.com/watch?v=abc "), Some("https://www.youtube.com/watch?v=abc".into()));
        assert_eq!(normalize("youtu.be/abc"), Some("https://youtu.be/abc".into()));
        assert_eq!(normalize("hello world"), None);
        assert_eq!(normalize("notalink"), None);
        assert_eq!(normalize(""), None);
    }

    #[test]
    fn sign_in_errors() {
        let bot = "yt-dlp: [youtube] UlfniLzuwa0: Sign in to confirm you're not a bot. Use --cookies-from-browser or --cookies for the authentication.";
        assert!(needs_sign_in(bot));
        assert!(needs_sign_in("yt-dlp: [youtube] x: Sign in to confirm your age. This video may be inappropriate for some users."));
        assert!(!needs_sign_in("yt-dlp: [youtube] x: Video unavailable"));
        assert!(!needs_sign_in("yt-dlp: Unable to download webpage: HTTP Error 404"));
    }

    #[test]
    fn browser_choices() {
        assert!(browsers_to_try(NO_BROWSER).is_empty());
        assert_eq!(browsers_to_try("firefox"), ["firefox"]);
        assert!(browsers_to_try("netscape").is_empty());
        // "auto" only offers browsers with a profile here, in BROWSERS order.
        let found = browsers_to_try(AUTO_BROWSER);
        let order: Vec<&str> = BROWSERS.iter().map(|(b, _)| *b).filter(|b| found.contains(b)).collect();
        assert_eq!(found, order);
        assert_eq!(browser_name("edge"), "Edge");
    }

    #[test]
    fn progress_lines() {
        assert_eq!(parse_progress("1048576 4194304"), Some(0.25));
        assert_eq!(parse_progress("1048576 NA"), None);
        assert_eq!(parse_progress("5 0"), None);
    }

    #[test]
    fn picked_languages() {
        let mut c = crate::config::Config::default();
        c.language = "de".into();
        apply_languages(&mut c, &[]);
        assert_eq!(c.language, "de");
        apply_languages(&mut c, &["ar".into()]);
        assert_eq!(c.language, "ar");
        apply_languages(&mut c, &["ar".into(), "en".into()]);
        assert_eq!((c.language.as_str(), c.meeting_languages.clone()), ("auto", vec!["ar".to_string(), "en".to_string()]));
    }
}
