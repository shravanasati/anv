use anyhow::{Result, bail};
use regex::Regex;
use reqwest::StatusCode;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;
use url::Url;

use crate::dbg_log;
use crate::providers::{AnimeProvider, parse_hls_master};
use crate::types::{EpisodeCounts, Provider, ShowInfo, StreamOption, Translation};

pub const MIRURO_BASE_URL: &str = "https://miruro.cx";

const MIRURO_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";

const CURL_IMPERSONATE_CANDIDATES: &[(&str, &[&str])] = &[
    ("curl-impersonate", &["--impersonate", "chrome136"]),
    ("curl_firefox135", &[]),
    ("curl_chrome136", &[]),
    ("curl_chrome116", &[]),
    ("curl_ff117", &[]),
];

static RE_EP_NUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:[,{;]number:|\.number=)([0-9]+(?:\.[0-9]+)?)"#).unwrap());
static RE_ITEM_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^\{?id:"([^"]+)""#).unwrap());
static RE_TITLE_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"title:\{([^}]*)\}"#).unwrap());
static RE_ENGLISH_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"english:"([^"]*)""#).unwrap());
static RE_ROMAJI_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"romaji:"([^"]*)""#).unwrap());
static RE_MAL_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"mal:\["([^"]+)"\]"#).unwrap());
static RE_SUB_VAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"subtitles:([a-zA-Z0-9_]+)[,}]"#).unwrap());
static RE_SUB_FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"file:"([^"]*)""#).unwrap());
static RE_SUB_LANG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:language:"en(?:-[^"]+|g)?"|language:"[Ee]nglish"|label:"[Ee]nglish")"#)
        .unwrap()
});
static RE_REFERER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"Referer:"([^"]*)""#).unwrap());
static RE_ORIGIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"Origin:"([^"]*)""#).unwrap());
static RE_STREAMS_ARRAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"streams:\[([^\]]*)\]"#).unwrap());
static RE_STREAM_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"url:"([^"]+)""#).unwrap());
static RE_STREAM_FORMAT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"format:"([^"]+)""#).unwrap());
static RE_STREAM_QUALITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"quality:"([^"]+)""#).unwrap());
static RE_AUDIO_URI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"URI="([^"]*)""#).unwrap());
static RE_QUALITY_NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(\d+)"#).unwrap());

#[derive(Debug, Clone)]
pub struct MiruroClient {
    client: reqwest::Client,
}

impl MiruroClient {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(MIRURO_USER_AGENT)
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self { client })
    }

    async fn get_text(&self, url: &str, headers: &[(&str, &str)]) -> Result<String> {
        let mut req = self.client.get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }

        if let Ok(resp) = req.send().await {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if status.is_success() && !is_cloudflare_challenge(&body) {
                return Ok(body);
            }
            if status != StatusCode::FORBIDDEN
                && status != StatusCode::SERVICE_UNAVAILABLE
                && !is_cloudflare_challenge(&body)
            {
                bail!("Request failed: HTTP {status} from {url}");
            }
            dbg_log!(
                "miruro",
                "reqwest hit {status} / Cloudflare on {url}, trying curl-impersonate"
            );
        }

        curl_impersonate_get(url, headers).await
    }
}

impl Default for MiruroClient {
    fn default() -> Self {
        Self::new().expect("failed to build MiruroClient")
    }
}

impl AnimeProvider for MiruroClient {
    async fn search_shows(&self, query: &str, _translation: Translation) -> Result<Vec<ShowInfo>> {
        let query_clean = query.trim();
        if query_clean.is_empty() {
            bail!("empty search query");
        }
        let mut url = Url::parse(&format!("{MIRURO_BASE_URL}/search"))?;
        url.query_pairs_mut().append_pair("q", query_clean);

        dbg_log!("miruro", "search '{query_clean}'");
        let html = self.get_text(url.as_str(), &[]).await?;
        Ok(parse_search_results(&html))
    }

    async fn fetch_episodes(
        &self,
        show_id: &str,
        _translation: Translation,
    ) -> Result<Vec<String>> {
        let url = format!("{MIRURO_BASE_URL}/watch/{show_id}/x?ep=1");
        dbg_log!("miruro", "fetch_episodes {url}");
        let html = self.get_text(&url, &[]).await?;
        let episodes = parse_episodes(&html);
        dbg_log!("miruro", "found {} episodes for {show_id}", episodes.len());
        Ok(episodes)
    }

    async fn fetch_streams(
        &self,
        show_id: &str,
        translation: Translation,
        episode: &str,
    ) -> Result<Vec<StreamOption>> {
        let url = format!("{MIRURO_BASE_URL}/watch/{show_id}/x?ep={episode}");
        dbg_log!("miruro", "fetch_streams {url}");
        let html = self.get_text(&url, &[]).await?;

        let candidates = parse_stream_candidates(&html, translation);
        if candidates.is_empty() {
            bail!(
                "No {} sources found for episode {episode}",
                translation.label()
            );
        }

        let mut all_streams = Vec::new();
        for cand in candidates {
            let mut req_headers: Vec<(&str, &str)> = Vec::new();
            if !cand.origin.is_empty() {
                req_headers.push(("Origin", &cand.origin));
            }
            if !cand.referer.is_empty() {
                req_headers.push(("Referer", &cand.referer));
            }

            let mut base_headers = HashMap::new();
            base_headers.insert("User-Agent".to_string(), MIRURO_USER_AGENT.to_string());
            if !cand.referer.is_empty() {
                base_headers.insert("Referer".to_string(), cand.referer.clone());
            }
            if !cand.origin.is_empty() {
                base_headers.insert("Origin".to_string(), cand.origin.clone());
            }

            if cand.is_hls {
                let playlist = match self.get_text(&cand.url, &req_headers).await {
                    Ok(p) if p.contains("#EXTM3U") => p,
                    Ok(_) => continue,
                    Err(err) => {
                        dbg_log!("miruro", "HLS fetch failed for {}: {err:#}", cand.url);
                        continue;
                    }
                };
                let audio_uri = extract_hls_audio_uri(&cand.url, &playlist);
                let mut streams = parse_hls_master(
                    &cand.url,
                    &playlist,
                    &cand.referer,
                    Provider::Miruro.display_name(),
                );
                for stream in &mut streams {
                    for (k, v) in &base_headers {
                        stream.headers.insert(k.clone(), v.clone());
                    }
                    stream.subtitle = cand.subtitle.clone();
                    stream.audio = audio_uri.clone();
                }
                all_streams.extend(streams);
            } else {
                let quality_label = if cand.quality_label.is_empty() {
                    "default".to_string()
                } else {
                    cand.quality_label.clone()
                };
                let quality_rank = RE_QUALITY_NUM
                    .captures(&quality_label)
                    .and_then(|c| c[1].parse::<i32>().ok())
                    .unwrap_or(0);
                all_streams.push(StreamOption {
                    provider: Provider::Miruro.display_name().to_string(),
                    url: cand.url,
                    quality_label,
                    quality_rank,
                    is_hls: false,
                    headers: base_headers,
                    subtitle: cand.subtitle,
                    audio: None,
                });
            }
        }

        if all_streams.is_empty() {
            bail!(
                "No playable {} streams found for episode {episode}",
                translation.label()
            );
        }

        all_streams.sort_by_key(|b| std::cmp::Reverse(b.quality_rank));
        Ok(all_streams)
    }
}

fn is_cloudflare_challenge(body: &str) -> bool {
    body.to_ascii_lowercase().contains("<title>just a moment")
}

async fn curl_impersonate_get(url: &str, headers: &[(&str, &str)]) -> Result<String> {
    for (bin, extra_args) in CURL_IMPERSONATE_CANDIDATES {
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(*extra_args);
        cmd.args([
            "-sL",
            "--max-time",
            "15",
            "-A",
            MIRURO_USER_AGENT,
            "-w",
            "\n%{http_code}",
        ]);
        for (k, v) in headers {
            cmd.arg("-H").arg(format!("{k}: {v}"));
        }
        cmd.arg(url);

        let output = match cmd.output().await {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };

        let raw = String::from_utf8_lossy(&output.stdout);
        let (body, code_str) = raw.rsplit_once('\n').unwrap_or((&raw, ""));
        let code: u16 = code_str.trim().parse().unwrap_or(0);

        if is_cloudflare_challenge(body) {
            bail!("blocked by Cloudflare even with {bin}. Try again later");
        }
        if !(200..300).contains(&code) {
            bail!("{bin} request failed: HTTP {code} from {url}");
        }
        return Ok(body.to_string());
    }

    bail!(
        "blocked by Cloudflare. Install curl-impersonate (e.g. curl-impersonate or curl_chrome136) or try again later"
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamCandidate {
    url: String,
    is_hls: bool,
    quality_label: String,
    referer: String,
    origin: String,
    subtitle: Option<String>,
}

pub fn parse_search_results(html: &str) -> Vec<ShowInfo> {
    let Some(items_line) = html.lines().find(|l| l.contains("items:[")) else {
        return Vec::new();
    };
    let Some((_, after_items)) = items_line.split_once("items:[") else {
        return Vec::new();
    };
    let items_slice = after_items
        .split(",entityItems:")
        .next()
        .unwrap_or(after_items)
        .trim_end_matches(']');

    let mut shows = Vec::new();
    for raw_item in items_slice.split("},{id:\"") {
        let item = if raw_item.starts_with("{id:\"") || raw_item.starts_with("id:\"") {
            raw_item.to_string()
        } else {
            format!("id:\"{raw_item}")
        };

        let Some(id) = RE_ITEM_ID.captures(&item).map(|c| c[1].to_string()) else {
            continue;
        };

        let title_block = RE_TITLE_BLOCK
            .captures(&item)
            .map(|c| c[1].to_string())
            .unwrap_or_default();

        let english = RE_ENGLISH_TITLE
            .captures(&title_block)
            .map(|c| c[1].trim().to_string())
            .filter(|s| !s.is_empty());
        let romaji = RE_ROMAJI_TITLE
            .captures(&title_block)
            .map(|c| c[1].trim().to_string())
            .filter(|s| !s.is_empty());

        let Some(title) = english.or(romaji) else {
            continue;
        };

        let mal_id = RE_MAL_ID.captures(&item).map(|c| c[1].to_string());

        shows.push(ShowInfo {
            id,
            title,
            mal_id,
            available_eps: EpisodeCounts::default(),
        });
    }

    shows
}

pub fn parse_episodes(html: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut nums: Vec<(f64, String)> = Vec::new();

    for cap in RE_EP_NUM.captures_iter(html) {
        let label = cap[1].to_string();
        if seen.insert(label.clone())
            && let Ok(val) = label.parse::<f64>()
        {
            nums.push((val, label));
        }
    }

    nums.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    nums.into_iter().map(|(_, label)| label).collect()
}

fn parse_stream_candidates(html: &str, translation: Translation) -> Vec<StreamCandidate> {
    let Some(tracks_line) = html.lines().find(|l| l.contains("tracks:[")) else {
        return Vec::new();
    };
    let Some((hoisted, after_tracks)) = tracks_line.split_once("tracks:[") else {
        return Vec::new();
    };
    let tracks_slice = after_tracks
        .split("],config:")
        .next()
        .unwrap_or(after_tracks);

    let wanted_kinds: &[&str] = match translation {
        Translation::Dub => &["dub"],
        Translation::Sub | Translation::Raw => &["ssub", "sub"],
    };

    for kind in wanted_kinds {
        let marker = format!("{{track:\"{kind}\"");
        let Some((_, after_kind)) = tracks_slice.split_once(&marker) else {
            continue;
        };
        let track_block = after_kind.split("{track:\"").next().unwrap_or(after_kind);

        let mut candidates = Vec::new();
        for prov_chunk in track_block.split("{provider:\"") {
            let subtitle = if translation == Translation::Raw {
                None
            } else {
                extract_english_subtitle(prov_chunk, hoisted)
            };

            for srv_chunk in prov_chunk.split("{server:\"").skip(1) {
                let referer = RE_REFERER
                    .captures(srv_chunk)
                    .map(|c| c[1].to_string())
                    .unwrap_or_default();
                let origin = RE_ORIGIN
                    .captures(srv_chunk)
                    .map(|c| c[1].to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| origin_from_url(&referer));

                let Some(streams_inner) = RE_STREAMS_ARRAY
                    .captures(srv_chunk)
                    .map(|c| c[1].to_string())
                else {
                    continue;
                };

                for stream_chunk in streams_inner.split("},{url:\"") {
                    let entry = if stream_chunk.starts_with("{url:\"")
                        || stream_chunk.starts_with("url:\"")
                    {
                        stream_chunk.to_string()
                    } else {
                        format!("url:\"{stream_chunk}")
                    };

                    let Some(url) = RE_STREAM_URL.captures(&entry).map(|c| c[1].to_string()) else {
                        continue;
                    };
                    let is_hls = RE_STREAM_FORMAT
                        .captures(&entry)
                        .map(|c| c[1].contains("hls"))
                        .unwrap_or(false);
                    let quality_label = RE_STREAM_QUALITY
                        .captures(&entry)
                        .map(|c| c[1].to_string())
                        .unwrap_or_default();

                    candidates.push(StreamCandidate {
                        url,
                        is_hls,
                        quality_label,
                        referer: referer.clone(),
                        origin: origin.clone(),
                        subtitle: subtitle.clone(),
                    });
                }
            }
        }

        if !candidates.is_empty() {
            return candidates;
        }
    }

    Vec::new()
}

fn extract_english_subtitle(prov_chunk: &str, hoisted: &str) -> Option<String> {
    let sub_scope = prov_chunk.split("servers:[").next().unwrap_or(prov_chunk);
    let inline_entries: Vec<&str> = sub_scope
        .split("},{")
        .filter(|e| RE_SUB_LANG.is_match(e))
        .collect();
    if let Some(sub) = pick_preferred_sub_file(&inline_entries) {
        return Some(sub);
    }

    let var_name = RE_SUB_VAR.captures(sub_scope).map(|c| c[1].to_string())?;
    let prefix = format!("{var_name}[");
    let hoisted_entries: Vec<String> = hoisted
        .split(';')
        .filter(|stmt| stmt.contains(&prefix) && RE_SUB_LANG.is_match(stmt))
        .map(|s| s.to_string())
        .collect();
    let refs: Vec<&str> = hoisted_entries.iter().map(String::as_str).collect();
    pick_preferred_sub_file(&refs)
}

fn pick_preferred_sub_file(entries: &[&str]) -> Option<String> {
    let mut first = None;
    for entry in entries {
        if let Some(file) = RE_SUB_FILE.captures(entry).map(|c| c[1].to_string())
            && !file.is_empty()
        {
            let lower = file.split('?').next().unwrap_or(&file).to_ascii_lowercase();
            if lower.ends_with(".jpg")
                || lower.ends_with(".jpeg")
                || lower.ends_with(".png")
                || lower.ends_with(".webp")
            {
                continue;
            }
            if entry.contains("default:true") {
                return Some(file);
            }
            if first.is_none() {
                first = Some(file);
            }
        }
    }
    first
}

fn origin_from_url(raw: &str) -> String {
    let Ok(parsed) = Url::parse(raw) else {
        return String::new();
    };
    match parsed.port() {
        Some(port) => format!(
            "{}://{}:{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or(""),
            port
        ),
        None => format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or("")),
    }
}

pub fn extract_hls_audio_uri(master_url: &str, content: &str) -> Option<String> {
    let base = Url::parse(master_url).ok();
    let mut fallback = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT-X-MEDIA:")
            && trimmed.contains("TYPE=AUDIO")
            && let Some(uri) = RE_AUDIO_URI.captures(trimmed).map(|c| c[1].to_string())
        {
            let resolved = if let Some(ref b) = base {
                b.join(&uri).map(|u| u.to_string()).unwrap_or(uri)
            } else {
                uri
            };
            if trimmed.contains("DEFAULT=YES") {
                return Some(resolved);
            }
            if fallback.is_none() {
                fallback = Some(resolved);
            }
        }
    }

    fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_search_results() {
        let html = r#"
<script>data={items:[{id:"bocchi-the-rock-123",external_ids:{anilist:["130003"],mal:["47917"]},title:{romaji:"Bocchi the Rock!",english:"Bocchi the Rock!"},format:"TV"},{id:"some-ova-456",external_ids:{anilist:["999"]},title:{romaji:"Some OVA",english:""},format:"OVA"}],entityItems:[]}</script>
"#;
        let results = parse_search_results(html);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, "bocchi-the-rock-123");
        assert_eq!(results[0].title, "Bocchi the Rock!");
        assert_eq!(results[0].mal_id.as_deref(), Some("47917"));

        assert_eq!(results[1].id, "some-ova-456");
        assert_eq!(results[1].title, "Some OVA");
        assert_eq!(results[1].mal_id, None);
    }

    #[test]
    fn test_parse_episodes_sorted_and_deduped() {
        let html = r#"
episodes=[{number:10},{number:2},{number:1},{number:12.5},{number:2}]; ep.number=3;
"#;
        let eps = parse_episodes(html);
        assert_eq!(eps, vec!["1", "2", "3", "10", "12.5"]);
    }

    #[test]
    fn test_parse_stream_candidates_inline_and_hoisted_subs() {
        let html = r#"
a[0]={language:"es",file:"https://cdn.example/es.vtt"};a[1]={language:"en-US",default:true,file:"https://cdn.example/hoisted-en.vtt"};tracks:[{track:"ssub",providers:[{provider:"kiwi",subtitles:a,servers:[{server:"hd-1",Referer:"https://embed.example/e/1",streams:[{url:"https://cdn.example/master.m3u8",format:"hls",quality:"auto"}]}]}]},{track:"dub",providers:[{provider:"kiwi",subtitles:[{language:"English",file:"https://cdn.example/dub.vtt"}],servers:[{server:"hd-2",Referer:"https://embed.example/e/2",streams:[{url:"https://cdn.example/1080.mp4",format:"mp4",quality:"1080p"}]}]}]}],config:{}
"#;
        let sub_cands = parse_stream_candidates(html, Translation::Sub);
        assert_eq!(sub_cands.len(), 1);
        assert!(sub_cands[0].is_hls);
        assert_eq!(sub_cands[0].origin, "https://embed.example");
        assert_eq!(
            sub_cands[0].subtitle.as_deref(),
            Some("https://cdn.example/hoisted-en.vtt")
        );

        let raw_cands = parse_stream_candidates(html, Translation::Raw);
        assert_eq!(raw_cands.len(), 1);
        assert_eq!(raw_cands[0].subtitle, None);

        let dub_cands = parse_stream_candidates(html, Translation::Dub);
        assert_eq!(dub_cands.len(), 1);
        assert!(!dub_cands[0].is_hls);
        assert_eq!(dub_cands[0].quality_label, "1080p");
        assert_eq!(
            dub_cands[0].subtitle.as_deref(),
            Some("https://cdn.example/dub.vtt")
        );
    }

    #[test]
    fn test_extract_hls_audio_uri() {
        let master = "https://cdn.example/hls/123/master.m3u8?token=abc";
        let playlist = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="Japanese",DEFAULT=NO,URI="audio_alt.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="Japanese",DEFAULT=YES,URI="audio_main.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1920x1080,AUDIO="audio"
1080/index.m3u8
"#;
        assert_eq!(
            extract_hls_audio_uri(master, playlist).as_deref(),
            Some("https://cdn.example/hls/123/audio_main.m3u8")
        );
    }
}
