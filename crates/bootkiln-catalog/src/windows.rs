//! Windows 11 download resolver with two official Microsoft tiers:
//!
//! 1. **Live download page** (`microsoft.com/en-us/software-download/windows11`), using the
//!    same connector requests the page makes in a browser (latest feature update, e.g. 26H2).
//! 2. **Static Microsoft CDN fallback** (`software-static.download.prss.microsoft.com`,
//!    Windows 11 25H2 Build 26200.6584 across all 38 languages with official SHA-256 hashes),
//!    used automatically whenever Microsoft's anti-bot endpoint refuses the request (e.g.
//!    error 715-123130, VPN/IP blocks, or DNS blockers on `vlscppe` / `ov-df`).
//!
//! Catalog previews ([`windows11_preview`]) read only the public download page (cached) and
//! never call Microsoft's rate-limited connector API until a download actually starts.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex_lite::Regex;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{Error, Release, http};

const PAGE: &str = "https://www.microsoft.com/en-us/software-download/windows11";
const API: &str = "https://www.microsoft.com/software-download-connector/api";
const PROFILE: &str = "606624d44113";
const ORG_ID: &str = "y6jn8c31";
const INSTANCE_ID: &str = "560dc9f3-1aa5-4a2f-b63c-9e18f8d0e175";
/// `DownloadType` of the x64 ISO in the link list.
const DOWNLOAD_X64: u32 = 1;

/// Pause between fetching `mdt.js` and submitting the ov-df telemetry reply.
const OV_DF_PAUSE: Duration = Duration::from_millis(250);
/// Retries on Microsoft's live connector API before falling back to the static CDN.
const MAX_LIVE_ATTEMPTS: usize = 2;
const RETRY_DELAY: Duration = Duration::from_millis(1500);
/// Reuse the scraped public download page across catalog opens and language switches.
const PAGE_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// Official Microsoft static CDN for Windows 11 25H2 (Build 26200.6584, Consumer x64).
/// Served publicly with `Accept-Ranges: bytes` and no anti-bot session gate or token expiry.
const STATIC_BASE: &str = "https://software-static.download.prss.microsoft.com/dbazure/\
    888969d5-f34g-4e03-ac9d-1f9786c66749/\
    26200.6584.250915-1905.25h2_ge_release_svc_refresh_CLIENT_CONSUMER_x64FRE_";
const STATIC_VERSION: &str = "25H2 · 26200.6584";
const STATIC_FILE_PREFIX: &str = "Win11_25H2";

/// Microsoft's language name used when no other is chosen.
pub const WINDOWS_LANGUAGE_FALLBACK: &str = "English";

struct Language {
    /// Microsoft's SKU language name (shown in the UI and sent to the connector API).
    name: &'static str,
    /// Prefix of the `<row> 64-bit` row in Microsoft's published SHA-256 table.
    checksum_row: &'static str,
    /// Lower-case BCP-47 locale in Microsoft's static ISO filenames.
    locale: &'static str,
    /// Official Microsoft SHA-256 of the static 25H2 (Build 26200.6584) x64 ISO.
    static_sha256: &'static str,
}

/// All 38 Windows 11 x64 multi-edition languages, sorted alphabetically by `name`.
const LANGUAGES: &[Language] = &[
    Language { name: "Arabic", checksum_row: "Arabic", locale: "ar-sa", static_sha256: "e29cdb5516dab968de81d5a64cf0cdbdaf2f0a016d14d2697df25f51cdfa0c87" },
    Language { name: "Brazilian Portuguese", checksum_row: "Brazilian Portuguese", locale: "pt-br", static_sha256: "ba16148fd43510ebafc0c2bd7e6064b4833facae45b8819346eb10ec36f2e536" },
    Language { name: "Bulgarian", checksum_row: "Bulgarian", locale: "bg-bg", static_sha256: "3c613718994fe91bad0685415f25690f8f16dc2290f46fac793a170fe63f2162" },
    Language { name: "Chinese (Simplified)", checksum_row: "Chinese Simplified", locale: "zh-cn", static_sha256: "3ba0e9ff816088f054077b94c2229ba290d984975ab5ced420123cd46dcecbd0" },
    Language { name: "Chinese (Traditional)", checksum_row: "Chinese Traditional", locale: "zh-tw", static_sha256: "b270f8ac25ad78d5e322e5f3b0cf9ca966ebcd2b31af752c36326d1191c3f080" },
    Language { name: "Croatian", checksum_row: "Croatian", locale: "hr-hr", static_sha256: "4ce6692dd8c227c55839a51b90e419461075718514de211985e307ada0c78df5" },
    Language { name: "Czech", checksum_row: "Czech", locale: "cs-cz", static_sha256: "b16c206be2a1ce6c0b0b799c38b0faf77656728a05aab8c4939805946386073e" },
    Language { name: "Danish", checksum_row: "Danish", locale: "da-dk", static_sha256: "75c02a851a9a0943d3afa7f45ffdc91d57d8dee264a96509569a9b82588f3d05" },
    Language { name: "Dutch", checksum_row: "Dutch", locale: "nl-nl", static_sha256: "af633c191a2af055b956262c0007ea1be0bbd05879054c7c431e2ee6fa497cbf" },
    Language { name: "English", checksum_row: "English", locale: "en-us", static_sha256: "d141f6030fed50f75e2b03e1eb2e53646c4b21e5386047cb860af5223f102a32" },
    Language { name: "English (United Kingdom)", checksum_row: "English International", locale: "en-gb", static_sha256: "baaeb6c90dd51648154b64c40c9e0c14d93a427f611a1bb49c8077fa2ff73364" },
    Language { name: "Estonian", checksum_row: "Estonian", locale: "et-ee", static_sha256: "ecf073238a37e9d49d993fbb266d5afbccd1723364fa6c5977ecc031703f2a67" },
    Language { name: "Finnish", checksum_row: "Finnish", locale: "fi-fi", static_sha256: "9e09dc0dede8dd20d8ebf879289c468675b44079492054b74f2e0a8075237913" },
    Language { name: "French", checksum_row: "French", locale: "fr-fr", static_sha256: "e6abce9656a638faf9b26cc95bc60d6c696481ff9b6fc482f269debe08d503d7" },
    Language { name: "French Canadian", checksum_row: "French Canadian", locale: "fr-ca", static_sha256: "cdd3a15988f43c4ab092cec864c5c678f259c64025ad341fcd22a9369b1b43e1" },
    Language { name: "German", checksum_row: "German", locale: "de-de", static_sha256: "bd8701d09bf1f0df94640778ae539a10f38cf828628529b3727690fc71fab30b" },
    Language { name: "Greek", checksum_row: "Greek", locale: "el-gr", static_sha256: "6f14cfcb51c41c6930fe3e027c0b819fc5bb2c7493540892f54049a1d6f70c07" },
    Language { name: "Hebrew", checksum_row: "Hebrew", locale: "he-il", static_sha256: "8490fea826276a8e8d6e29393c321ff89f8ff984b5a2ddf335330eae7245d8e1" },
    Language { name: "Hungarian", checksum_row: "Hungarian", locale: "hu-hu", static_sha256: "153d7861aa23fede992e238c926dbf5c248ba38866338b2a5935b3e4546417b2" },
    Language { name: "Italian", checksum_row: "Italian", locale: "it-it", static_sha256: "b04c6ca05bb505267346fa3da0f8dbe5c30c8e9db9edaa7cd3d6fe171838cc9b" },
    Language { name: "Japanese", checksum_row: "Japanese", locale: "ja-jp", static_sha256: "97750785b369829cef6da08662267c93dd93536cbf73de46463afe6e101f66e2" },
    Language { name: "Korean", checksum_row: "Korean", locale: "ko-kr", static_sha256: "8e951feeb9da75ca0028f1aef0655851136f5392981fc09df3c22eadb7fd3c8a" },
    Language { name: "Latvian", checksum_row: "Latvian", locale: "lv-lv", static_sha256: "640aa46283c4aa3b204c2c77169feb80f098093adab3c7466672d73185cb927a" },
    Language { name: "Lithuanian", checksum_row: "Lithuanian", locale: "lt-lt", static_sha256: "ca98925c7f5176e311de90d9802633cfbc17e2b50ef90d530f38b6b1f699b3b9" },
    Language { name: "Norwegian", checksum_row: "Norwegian", locale: "nb-no", static_sha256: "83ebe42f2ed2a954954d9f03a2e18569a7cad9dc6fff955f3323adf297c965f8" },
    Language { name: "Polish", checksum_row: "Polish", locale: "pl-pl", static_sha256: "5f18da539058ca9c9b7863a8b631cb293d99100081941e0ba93d34d0d953a276" },
    Language { name: "Portuguese", checksum_row: "Portuguese", locale: "pt-pt", static_sha256: "8cfa9b2481795ae6c9d33fafcdfc70aec3e8f4ef4e147ba4d2a804405bd8103e" },
    Language { name: "Romanian", checksum_row: "Romanian", locale: "ro-ro", static_sha256: "a1a01f8885e33a47d88d2bb180f81a4a1793a3c316744e1c7f42619e6104e712" },
    Language { name: "Russian", checksum_row: "Russian", locale: "ru-ru", static_sha256: "e1efe78f43a1e059912fc600bbcecac349a33f8bb7b1562b0a2966c31e9674bc" },
    Language { name: "Serbian Latin", checksum_row: "Serbian Latin", locale: "sr-latn-rs", static_sha256: "93d4fe828081c290762decbfacd72b5445719e4d08deea06eddd32e67a147d03" },
    Language { name: "Slovak", checksum_row: "Slovak", locale: "sk-sk", static_sha256: "f9f02b56947d5377e6abbe8f1686982df8f5750f2a91d5058129a703a7c99a87" },
    Language { name: "Slovenian", checksum_row: "Slovenian", locale: "sl-si", static_sha256: "f40fad5b6e9a3f8de4b0a0396fd2372c5bf111888309cb18aaf0b764d7b56a9e" },
    Language { name: "Spanish", checksum_row: "Spanish", locale: "es-es", static_sha256: "5f53774dcadf7f0aea1c6424a937fcfffe79b4d00aea83e17a5c5accd48cd6de" },
    Language { name: "Spanish (Mexico)", checksum_row: "Spanish (Mexico)", locale: "es-mx", static_sha256: "849a4f12741862e182500f360c1b6a45b8824f81fd2fd0cf6edf773ab2079c4d" },
    Language { name: "Swedish", checksum_row: "Swedish", locale: "sv-se", static_sha256: "34827982414f7e2c3614f353ed8af91beb7ac5f015b9c27f5eb320ae6163ed6a" },
    Language { name: "Thai", checksum_row: "Thai", locale: "th-th", static_sha256: "2792a7787186a45f331ebc95b5f78c1cfd3314400a98189c06f836062eb48cd5" },
    Language { name: "Turkish", checksum_row: "Turkish", locale: "tr-tr", static_sha256: "0c2b2c3bc88b1d59723eebd5f66f5f2f931566022cacf03354002c7b8d75063e" },
    Language { name: "Ukrainian", checksum_row: "Ukrainian", locale: "uk-ua", static_sha256: "f7c4460b77eb8c0150118d52c24468fdaca72b1fefa68a09ddd58d5ced66fc8b" },
];

static PAGE_CACHE: Mutex<Option<(Instant, PageInfo)>> = Mutex::new(None);
static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
struct PageInfo {
    edition: String,
    version: Option<String>,
    checksums: Vec<(String, String)>,
}

/// Microsoft's language name for a Windows locale such as `de-DE`, if it offers one.
pub fn default_windows_language(locale: &str) -> Option<&'static str> {
    let lower = locale.replace('_', "-").to_ascii_lowercase();
    let (language, region) = lower.split_once('-').unwrap_or((&lower, ""));
    let name = match (language, region) {
        ("en", "us") => "English",
        ("en", _) => "English (United Kingdom)",
        ("pt", "br") => "Brazilian Portuguese",
        ("pt", _) => "Portuguese",
        ("fr", "ca") => "French Canadian",
        ("fr", _) => "French",
        ("es", "es") => "Spanish",
        ("es", _) => "Spanish (Mexico)",
        ("zh", "tw" | "hk" | "mo") => "Chinese (Traditional)",
        ("zh", _) => "Chinese (Simplified)",
        ("sr", _) => "Serbian Latin",
        ("nb" | "nn" | "no", _) => "Norwegian",
        _ => match language {
            "ar" => "Arabic",
            "bg" => "Bulgarian",
            "hr" => "Croatian",
            "cs" => "Czech",
            "da" => "Danish",
            "nl" => "Dutch",
            "et" => "Estonian",
            "fi" => "Finnish",
            "de" => "German",
            "el" => "Greek",
            "he" => "Hebrew",
            "hu" => "Hungarian",
            "it" => "Italian",
            "ja" => "Japanese",
            "ko" => "Korean",
            "lv" => "Latvian",
            "lt" => "Lithuanian",
            "pl" => "Polish",
            "ro" => "Romanian",
            "ru" => "Russian",
            "sk" => "Slovak",
            "sl" => "Slovenian",
            "sv" => "Swedish",
            "th" => "Thai",
            "tr" => "Turkish",
            "uk" => "Ukrainian",
            _ => return None,
        },
    };
    Some(name)
}

/// Match a language name, checksum-table alias (e.g. `"English International"`), or locale
/// (e.g. `"de-DE"`) to its canonical entry in [`LANGUAGES`].
fn find_language(query: &str) -> Option<&'static Language> {
    let trimmed = query.trim();
    if let Some(found) = LANGUAGES.iter().find(|l| l.name == trimmed) {
        return Some(found);
    }
    let normalized = trimmed.replace('_', "-");
    if let Some(found) = LANGUAGES.iter().find(|l| {
        l.name.eq_ignore_ascii_case(trimmed)
            || l.checksum_row.eq_ignore_ascii_case(trimmed)
            || l.locale.eq_ignore_ascii_case(&normalized)
    }) {
        return Some(found);
    }
    let mapped = default_windows_language(trimmed)?;
    LANGUAGES.iter().find(|l| l.name == mapped)
}

fn all_languages() -> Vec<String> {
    LANGUAGES.iter().map(|l| l.name.to_owned()).collect()
}

/// Whether `url` is a short-lived signed Microsoft download URL that must be refreshed on
/// resume (unlike static CDN links, which do not expire).
pub fn is_expiring_windows_url(url: &str) -> bool {
    url.starts_with("https://software.download.prss.microsoft.com/")
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Skus {
    skus: Option<Vec<Sku>>,
    validation_container: Option<Validation>,
    errors: Option<Vec<ValidationError>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Sku {
    id: String,
    language: String,
    product_display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Links {
    product_download_options: Option<Vec<Link>>,
    validation_container: Option<Validation>,
    errors: Option<Vec<ValidationError>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Link {
    uri: String,
    download_type: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Validation {
    errors: Vec<ValidationError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ValidationError {
    value: Option<String>,
}

/// Catalog preview for the GUI: learns the version and languages without calling
/// Microsoft's rate-limited connector API (`url` stays empty until the download starts).
/// Falls back to the static CDN if Microsoft's download page itself cannot be reached.
pub(crate) fn windows11_preview(language: &str) -> Result<Release, Error> {
    let lang = find_language(language)
        .ok_or_else(|| Error::Format(format!("Microsoft offers no {language} Windows 11 ISO")))?;
    match cached_page() {
        Ok(page) => Ok(Release {
            entry: "windows11".into(),
            version: page.version.unwrap_or_else(|| "Latest".into()),
            file_name: String::new(),
            url: String::new(),
            sha256: checksum_in(&page.checksums, lang.name).unwrap_or_default(),
            size: None,
            language: Some(lang.name.to_owned()),
            languages: all_languages(),
        }),
        Err(page_err) => windows11_static(lang).map_err(|_| page_err),
    }
}

/// Full downloadable release: tries Microsoft's live page for the newest feature update,
/// then falls back automatically to Microsoft's static public CDN if Microsoft refuses.
pub(crate) fn windows11(language: &str) -> Result<Release, Error> {
    let lang = find_language(language)
        .ok_or_else(|| Error::Format(format!("Microsoft offers no {language} Windows 11 ISO")))?;
    match windows11_live(lang) {
        Ok(release) => Ok(release),
        Err(live_err) => windows11_static(lang).map_err(|_| live_err),
    }
}

fn windows11_live(lang: &Language) -> Result<Release, Error> {
    let page = cached_page()?;
    let mut last_err = None;
    for attempt in 0..MAX_LIVE_ATTEMPTS {
        if attempt > 0 {
            thread::sleep(RETRY_DELAY);
        }
        match windows11_live_once(&page, lang) {
            Ok(release) => return Ok(release),
            Err(e @ Error::Http(_)) => last_err = Some(e),
            // Explicit refusals (e.g. SentinelReject) will not clear in a second; fall back right away.
            Err(e) => return Err(e),
        }
    }
    Err(last_err.expect("at least one attempt"))
}

fn windows11_live_once(page: &PageInfo, lang: &Language) -> Result<Release, Error> {
    let session = session_id();
    whitelist_session(&session)?;
    let skus: Skus = connector_json(&format!(
        "{API}/getskuinformationbyproductedition?profile={PROFILE}&productEditionId={}\
         &SKU=undefined&friendlyFileName=undefined&Locale=en-US&sessionID={session}",
        page.edition
    ))?;
    refused(&skus.validation_container, &skus.errors)?;
    let skus = skus.skus.unwrap_or_default();
    let mut languages: Vec<String> = skus.iter().map(|s| s.language.clone()).collect();
    languages.sort();
    languages.dedup();
    let sku = skus
        .iter()
        .find(|s| s.language == lang.name)
        .ok_or_else(|| Error::Format(format!("Microsoft offers no {} Windows 11 ISO", lang.name)))?;
    let version = sku.product_display_name.rsplit(" - ").next().unwrap_or(&sku.product_display_name).to_owned();

    let links: Links = connector_json(&format!(
        "{API}/GetProductDownloadLinksBySku?profile={PROFILE}&productEditionId=undefined&SKU={}\
         &friendlyFileName=undefined&Locale=en-US&sessionID={session}",
        sku.id
    ))?;
    refused(&links.validation_container, &links.errors)?;
    let url = links
        .product_download_options
        .unwrap_or_default()
        .into_iter()
        .find(|l| l.download_type == DOWNLOAD_X64)
        .map(|l| l.uri)
        .ok_or_else(|| Error::MicrosoftRefused("no x64 download link was returned".into()))?;
    // Confirm the signed CDN link actually accepts requests before committing to it.
    let size = http::content_length(&url)
        .filter(|&n| n > 0)
        .ok_or_else(|| Error::MicrosoftRefused("the generated download link is unreachable".into()))?;
    let file_name = url.split('?').next().and_then(|p| p.rsplit('/').next()).unwrap_or("Windows11.iso").to_owned();
    let sha256 = checksum_in(&page.checksums, lang.name)
        .ok_or_else(|| Error::Format(format!("Microsoft's page publishes no checksum for {}", lang.name)))?;

    Ok(Release {
        entry: "windows11".into(),
        version,
        size: Some(size),
        file_name,
        url,
        sha256,
        language: Some(lang.name.to_owned()),
        languages,
    })
}

/// Official Microsoft static CDN fallback (Windows 11 25H2 Build 26200.6584, Consumer x64).
fn windows11_static(lang: &Language) -> Result<Release, Error> {
    let url = static_url(lang.locale);
    let size = http::content_length(&url)
        .filter(|&n| n > 0)
        .ok_or_else(|| Error::Http(format!("{url}: unavailable")))?;
    Ok(Release {
        entry: "windows11".into(),
        version: STATIC_VERSION.into(),
        size: Some(size),
        file_name: format!("{STATIC_FILE_PREFIX}_{}_x64.iso", lang.locale),
        url,
        sha256: lang.static_sha256.into(),
        language: Some(lang.name.to_owned()),
        languages: all_languages(),
    })
}

fn static_url(locale: &str) -> String {
    format!("{STATIC_BASE}{locale}.iso")
}

fn cached_page() -> Result<PageInfo, Error> {
    {
        let guard = PAGE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((fetched, info)) = guard.as_ref()
            && fetched.elapsed() < PAGE_CACHE_TTL
        {
            return Ok(info.clone());
        }
    }
    let html = http::text(PAGE, &[("Accept-Language", "en-US,en;q=0.9")])?;
    let info = parse_page(&html)?;
    let mut guard = PAGE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((Instant::now(), info.clone()));
    Ok(info)
}

fn parse_page(page: &str) -> Result<PageInfo, Error> {
    let edition = Regex::new(r#"(?i)<option[^>]*value="(\d+)"[^>]*>\s*Windows 11\s*\(multi-edition ISO for x64 devices\)\s*</option>"#)
        .expect("valid regex")
        .captures(page)
        .map(|c| c[1].to_owned())
        .ok_or_else(|| Error::Format("Microsoft's page lists no x64 multi-edition ISO".into()))?;
    let version = Regex::new(r"\bVersion\s+(\d{2}H[12])\b")
        .expect("valid regex")
        .captures(page)
        .map(|c| c[1].to_owned());
    let rows = Regex::new(r"<tr><td>([^<]+)</td><td>([0-9A-Fa-f]{64})</td></tr>").expect("valid regex");
    let checksums = rows
        .captures_iter(page)
        .map(|c| (c[1].trim().to_owned(), c[2].to_ascii_lowercase()))
        .collect();
    Ok(PageInfo { edition, version, checksums })
}

/// The checksum table row "<language> 64-bit" parsed from the download page.
fn checksum_in(rows: &[(String, String)], language: &str) -> Option<String> {
    let row_name = find_language(language).map_or(language, |l| l.checksum_row);
    let wanted = format!("{row_name} 64-bit");
    rows.iter().find(|(label, _)| label == &wanted).map(|(_, hash)| hash.clone())
}

/// Microsoft only answers sessions that were "seen" by its fraud-protection endpoints.
fn whitelist_session(session: &str) -> Result<(), Error> {
    http::text(&format!("https://vlscppe.microsoft.com/tags?org_id={ORG_ID}&session_id={session}"), &[])?;
    let script = http::text(
        &format!("https://ov-df.microsoft.com/mdt.js?instanceId={INSTANCE_ID}&PageId=si&session_id={session}"),
        &[],
    )?;
    let w = Regex::new(r"[?&]w=([A-Fa-f0-9]+)").expect("valid regex").captures(&script).map(|c| c[1].to_owned());
    let rticks = Regex::new(r#"rticks="\+?(\d+)"#).expect("valid regex").captures(&script).map(|c| c[1].to_owned());
    let (Some(w), Some(rticks)) = (w, rticks) else {
        return Err(Error::MicrosoftRefused("the session check script changed".into()));
    };
    thread::sleep(OV_DF_PAUSE);
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    http::text(
        &format!(
            "https://ov-df.microsoft.com/?session_id={session}&CustomerId={INSTANCE_ID}&PageId=si\
             &w={w}&mdt={millis}&rticks={rticks}"
        ),
        &[],
    )?;
    Ok(())
}

fn refused(validation: &Option<Validation>, top_level: &Option<Vec<ValidationError>>) -> Result<(), Error> {
    let err = validation.as_ref().and_then(|v| v.errors.first()).or_else(|| top_level.as_deref().and_then(<[_]>::first));
    match err {
        Some(e) => Err(Error::MicrosoftRefused(e.value.clone().unwrap_or_else(|| "unknown reason".into()))),
        None => Ok(()),
    }
}

fn connector_json<T: for<'de> Deserialize<'de>>(url: &str) -> Result<T, Error> {
    serde_json::from_str(&http::text(url, &[("Referer", PAGE)])?)
        .map_err(|e| Error::Format(format!("Microsoft API: {e}")))
}

/// A random GUID-shaped session id (Microsoft only checks the format).
fn session_id() -> String {
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{:?}{:?}{seq}", SystemTime::now(), thread::current().id());
    let h = Sha256::digest(seed.as_bytes());
    let hex: String = h.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-4{}-a{}-{}", &hex[..8], &hex[8..12], &hex[13..16], &hex[17..20], &hex[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn checksum_rows_by_language_and_alias() {
        let html = r#"<option value="3813">Windows 11 (multi-edition ISO for x64 devices)</option>
            <p>Windows 11 2026 Update | Version 26H2</p>
            <tr><td>English International 64-bit</td><td>7E3F373BD3C2321B5D5125DFCF718DFBF1A0ABC50A267118669951890DF98A5D</td></tr>
            <tr><td>English 64-bit</td><td>BD4307DF32BC8AF33B39CCECB1174AEB345386630F89A2B86C7A4E36B55EA650</td></tr>
            <tr><td>Chinese Simplified 64-bit</td><td>1111111111111111111111111111111111111111111111111111111111111111</td></tr>"#;
        let page = parse_page(html).unwrap();
        assert_eq!(page.edition, "3813");
        assert_eq!(page.version.as_deref(), Some("26H2"));
        assert_eq!(
            checksum_in(&page.checksums, "English").as_deref(),
            Some("bd4307df32bc8af33b39ccecb1174aeb345386630f89a2b86c7a4e36b55ea650")
        );
        assert!(checksum_in(&page.checksums, "English (United Kingdom)").unwrap().starts_with("7e3f"));
        assert!(checksum_in(&page.checksums, "Chinese (Simplified)").is_some());
        assert_eq!(checksum_in(&page.checksums, "German"), None);
    }

    #[test]
    fn locales_and_aliases_map_to_canonical_languages() {
        assert_eq!(default_windows_language("en-US"), Some("English"));
        assert_eq!(default_windows_language("en-GB"), Some("English (United Kingdom)"));
        assert_eq!(default_windows_language("de-DE"), Some("German"));
        assert_eq!(default_windows_language("pt-BR"), Some("Brazilian Portuguese"));
        assert_eq!(default_windows_language("zh-TW"), Some("Chinese (Traditional)"));
        assert_eq!(default_windows_language("xx-YY"), None);

        assert_eq!(find_language("English International").map(|l| l.name), Some("English (United Kingdom)"));
        assert_eq!(find_language("de-DE").map(|l| l.name), Some("German"));
        assert_eq!(find_language("german").map(|l| l.name), Some("German"));
        assert_eq!(find_language("en_GB").map(|l| l.locale), Some("en-gb"));
        assert!(find_language("Klingon").is_none());
    }

    #[test]
    fn static_language_table_is_complete_sorted_and_well_formed() {
        assert_eq!(LANGUAGES.len(), 38);
        let mut names = HashSet::new();
        let mut locales = HashSet::new();
        let mut hashes = HashSet::new();
        for pair in LANGUAGES.windows(2) {
            assert!(pair[0].name < pair[1].name, "LANGUAGES must stay sorted: {} >= {}", pair[0].name, pair[1].name);
        }
        for lang in LANGUAGES {
            assert!(names.insert(lang.name), "duplicate name {}", lang.name);
            assert!(locales.insert(lang.locale), "duplicate locale {}", lang.locale);
            assert!(hashes.insert(lang.static_sha256), "duplicate hash for {}", lang.name);
            assert_eq!(lang.static_sha256.len(), 64, "bad sha256 length for {}", lang.name);
            assert!(
                lang.static_sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "non-lowercase-hex sha256 for {}",
                lang.name
            );
            assert_eq!(default_windows_language(lang.locale), Some(lang.name), "round-trip failed for {}", lang.locale);
        }
    }

    #[test]
    fn expiring_vs_static_urls_are_distinguished() {
        assert!(is_expiring_windows_url("https://software.download.prss.microsoft.com/dbazure/Win11.iso?t=abc"));
        assert!(!is_expiring_windows_url(&static_url("en-us")));
        assert!(!is_expiring_windows_url(""));
    }

    #[test]
    fn detects_both_nested_and_top_level_microsoft_errors() {
        let top: Links = serde_json::from_str(
            r#"{"Errors":[{"Key":"ErrorSettings.SentinelReject","Value":"Sentinel marked this request as rejected.","Type":8}]}"#,
        )
        .unwrap();
        let err = refused(&top.validation_container, &top.errors).unwrap_err();
        assert!(matches!(&err, Error::MicrosoftRefused(m) if m.contains("Sentinel")), "{err:?}");

        let nested: Skus =
            serde_json::from_str(r#"{"ValidationContainer":{"Errors":[{"Value":"We are unable to complete your request"}]}}"#)
                .unwrap();
        let err = refused(&nested.validation_container, &nested.errors).unwrap_err();
        assert!(matches!(&err, Error::MicrosoftRefused(m) if m.contains("unable to complete")), "{err:?}");
    }

    #[test]
    fn session_ids_are_guid_shaped_and_distinct() {
        let a = session_id();
        let b = session_id();
        assert_eq!(a.len(), 36);
        assert_eq!(a.matches('-').count(), 4);
        assert_ne!(a, b);
    }
}
