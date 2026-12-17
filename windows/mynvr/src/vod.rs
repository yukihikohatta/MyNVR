//! HLS for recordings, the replacement for nginx-vod-module.
//!
//! Requests under /vod/ name a mapping and a file, for example
//! /vod/front/start/1700000000/end/1700003600/master.m3u8. The mapping is
//! JSON from MyNVR's API at /vod/front/start/1700000000/end/1700003600,
//! listing the recording files, where to start in each and how long to play
//! each, in the format of nginx-vod-module's mapped mode. Every clip is served
//! as one fMP4 media segment, like nginx-vod-module does for the key frame
//! durations MyNVR sets. Clips whose audio is missing or broken get silence
//! in its place.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use futures_util::future::BoxFuture;
use regex::Regex;
use serde_json::Value;

use crate::mp4::{self, Fragment, Movie, Track};

pub const PLAYLIST_TYPE: &str = "application/vnd.apple.mpegurl";
pub const MEDIA_TYPE: &str = "video/mp4";

// nginx-vod-module settings from the container's nginx.conf
const MAX_MAPPING_SIZE: usize = 1024 * 1024;
const MAPPING_CACHE_SECONDS: u64 = 600;
/// Mappings marked as not cacheable are reused briefly, so the requests for
/// the playlist and the segments that follow it see the same clips
const UNCACHED_MAPPING_SECONDS: u64 = 5;
const MAPPING_CACHE_SIZE: usize = 256;
const MOVIE_CACHE_SIZE: usize = 512;

#[derive(Debug, Clone)]
pub struct VodError {
    pub status: u16,
    pub message: String,
}

impl fmt::Display for VodError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for VodError {}

fn error(status: u16, message: impl Into<String>) -> VodError {
    VodError {
        status,
        message: message.into(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    pub path: String,
    pub start_ms: i64,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mapping {
    pub clips: Vec<Clip>,
    pub discontinuity: bool,
    pub cacheable: bool,
}

/// Fetches a mapping from the API: (api path, request headers) to
/// (status, body).
pub type MappingFetcher =
    Arc<dyn Fn(String, Vec<(String, String)>) -> BoxFuture<'static, (u16, Bytes)> + Send + Sync>;

fn as_int(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|f| f as i64))
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
}

fn truthy(value: Option<&Value>, default: bool) -> bool {
    match value {
        None => default,
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn parse_mapping(body: &[u8]) -> Result<Mapping, VodError> {
    let data: Value =
        serde_json::from_slice(body).map_err(|e| error(502, format!("invalid mapping: {e}")))?;
    let durations: Vec<i64> = data
        .get("durations")
        .and_then(Value::as_array)
        .ok_or_else(|| error(502, "invalid mapping: no durations"))?
        .iter()
        .map(|d| as_int(d).ok_or_else(|| error(502, "invalid mapping: bad duration")))
        .collect::<Result<_, _>>()?;
    let clips = data
        .get("sequences")
        .and_then(|s| s.get(0))
        .and_then(|s| s.get("clips"))
        .and_then(Value::as_array)
        .ok_or_else(|| error(502, "invalid mapping: no clips"))?;

    if durations.len() != clips.len() {
        return Err(error(502, "mapping durations do not match its clips"));
    }

    let mut parsed = Vec::new();

    for (clip, duration) in clips.iter().zip(durations) {
        let kind = clip.get("type").and_then(Value::as_str).unwrap_or("source");
        let path = clip.get("path").and_then(Value::as_str).unwrap_or("");

        if kind != "source" || path.is_empty() {
            return Err(error(502, "unsupported clip in mapping"));
        }

        parsed.push(Clip {
            path: path.to_string(),
            start_ms: clip.get("clipFrom").and_then(as_int).unwrap_or(0),
            duration_ms: duration,
        });
    }

    if parsed.is_empty() {
        return Err(error(404, "mapping has no clips"));
    }

    Ok(Mapping {
        clips: parsed,
        discontinuity: truthy(data.get("discontinuity"), false),
        cacheable: truthy(data.get("cache"), true),
    })
}

/// When the first frame of a recording is presented, in seconds.
///
/// MyNVR measures clipFrom with ffprobe, which applies the edit list that
/// offsets the first frame when there are B-frames.
fn time_origin(movie: &Movie) -> f64 {
    let Some(video) = movie.video() else {
        return 0.0;
    };

    let first = (0..video.sample_count().min(16))
        .map(|i| video.pts(i))
        .min()
        .unwrap_or(0);
    first as f64 / video.timescale as f64
}

/// How long the samples of a fragment for a track last.
fn seconds(fragment: &Fragment, track: &Track) -> f64 {
    fragment.durations.iter().sum::<i64>() as f64 / track.timescale as f64
}

/// The track part of nginx-vod-module file names, such as -v1-a1.
fn track_suffix(movie: &Movie) -> String {
    format!(
        "{}{}",
        if movie.video().is_some() { "-v1" } else { "" },
        if movie.audio().is_some() { "-a1" } else { "" }
    )
}

/// A small cache that forgets the least recently used entries.
struct Lru<K, V> {
    entries: HashMap<K, V>,
    order: VecDeque<K>,
    capacity: usize,
}

impl<K: Clone + Eq + std::hash::Hash, V: Clone> Lru<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let value = self.entries.get(key)?.clone();
        self.order.retain(|k| k != key);
        self.order.push_back(key.clone());
        Some(value)
    }

    fn put(&mut self, key: K, value: V) {
        self.order.retain(|k| k != &key);
        self.order.push_back(key.clone());
        self.entries.insert(key, value);

        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }
}

type MovieEntry = (SystemTime, u64, Arc<Movie>);
/// A mapping by API path and user, with when it expires
type MappingCache = Lru<(String, String), (Instant, Arc<Mapping>)>;
type PendingMappings = HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>;

pub struct VodServer {
    fetch: MappingFetcher,
    mappings: Mutex<MappingCache>,
    pending: Mutex<PendingMappings>,
    movies: Arc<Mutex<Lru<String, MovieEntry>>>,
    init_name: Regex,
    segment_name: Regex,
    index_name: Regex,
}

impl VodServer {
    pub fn new(fetch: MappingFetcher) -> Self {
        Self {
            fetch,
            mappings: Mutex::new(Lru::new(MAPPING_CACHE_SIZE)),
            pending: Mutex::new(HashMap::new()),
            movies: Arc::new(Mutex::new(Lru::new(MOVIE_CACHE_SIZE))),
            init_name: Regex::new(r"^init(?:-(\d+))?(?:-[va]\d+)*\.mp4$").unwrap(),
            segment_name: Regex::new(r"^seg-(\d+)(?:-[va]\d+)*\.m4s$").unwrap(),
            index_name: Regex::new(r"^index(?:-[va]\d+)*\.m3u8$").unwrap(),
        }
    }

    fn cached_mapping(&self, key: &(String, String)) -> Option<Arc<Mapping>> {
        let mut mappings = self.mappings.lock().unwrap();

        match mappings.get(key) {
            Some((expires, mapping)) if expires > Instant::now() => Some(mapping),
            _ => None,
        }
    }

    async fn mapping(
        &self,
        api_path: String,
        headers: Vec<(String, String)>,
        scope: &str,
    ) -> Result<Arc<Mapping>, VodError> {
        // the API checks camera access, so cached mappings are per user
        let key = (api_path.clone(), scope.to_string());

        if let Some(mapping) = self.cached_mapping(&key) {
            return Ok(mapping);
        }

        // one request for a mapping at a time, the others wait for it
        let lock = self
            .pending
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_default()
            .clone();
        let _guard = lock.lock().await;

        if let Some(mapping) = self.cached_mapping(&key) {
            return Ok(mapping);
        }

        let result = async {
            let (status, body) = (self.fetch)(api_path, headers).await;

            if status != 200 {
                return Err(error(
                    if status == 404 { 404 } else { 502 },
                    format!("mapping request returned {status}"),
                ));
            }

            if body.len() > MAX_MAPPING_SIZE {
                return Err(error(502, "mapping response is too large"));
            }

            let mapping = Arc::new(parse_mapping(&body)?);
            let ttl = if mapping.cacheable {
                MAPPING_CACHE_SECONDS
            } else {
                UNCACHED_MAPPING_SECONDS
            };
            self.mappings.lock().unwrap().put(
                key.clone(),
                (Instant::now() + Duration::from_secs(ttl), mapping.clone()),
            );
            Ok(mapping)
        }
        .await;

        let mut pending = self.pending.lock().unwrap();

        if pending.get(&key).is_some_and(|l| Arc::strong_count(l) <= 2) {
            pending.remove(&key);
        }

        result
    }

    fn load_movie(
        movies: &Mutex<Lru<String, MovieEntry>>,
        path: &str,
    ) -> Result<Arc<Movie>, VodError> {
        let metadata = std::fs::metadata(path)
            .map_err(|_| error(404, format!("recording not found: {path}")))?;
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let size = metadata.len();

        if let Some((cached_modified, cached_size, movie)) =
            movies.lock().unwrap().get(&path.to_string())
            && cached_modified == modified
            && cached_size == size
        {
            return Ok(movie);
        }

        let movie = Arc::new(mp4::read_movie(path).map_err(|e| match e {
            mp4::Mp4Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
                error(404, format!("recording not found: {path}"))
            }
            other => error(500, format!("unable to read recording {path}: {other}")),
        })?);
        movies
            .lock()
            .unwrap()
            .put(path.to_string(), (modified, size, movie.clone()));
        Ok(movie)
    }

    async fn movie(&self, path: &str) -> Result<Arc<Movie>, VodError> {
        let movies = self.movies.clone();
        let path = path.to_string();
        tokio::task::spawn_blocking(move || Self::load_movie(&movies, &path))
            .await
            .map_err(|e| error(500, format!("unable to read recording: {e}")))?
    }

    /// Serve a file under /vod/, returning its content type and body.
    pub async fn handle(
        &self,
        relative_path: &str,
        query: &str,
        headers: Vec<(String, String)>,
        scope: &str,
    ) -> Result<(&'static str, Vec<u8>), VodError> {
        let Some((base, file_name)) = relative_path.rsplit_once('/') else {
            return Err(error(404, "no mapping in path"));
        };

        if base.is_empty() || file_name.is_empty() {
            return Err(error(404, "no mapping in path"));
        }

        let api_path = format!("/vod/{}", crate::gateway::quote(base));
        let mapping = self.mapping(api_path, headers, scope).await?;
        let args = if query.is_empty() {
            String::new()
        } else {
            format!("?{query}")
        };

        if file_name == "master.m3u8" {
            return Ok((PLAYLIST_TYPE, self.master_playlist(&mapping, &args).await?));
        }

        if self.index_name.is_match(file_name) {
            return Ok((PLAYLIST_TYPE, self.media_playlist(&mapping, &args).await?));
        }

        if let Some(captures) = self.init_name.captures(file_name) {
            let index = captures
                .get(1)
                .and_then(|m| m.as_str().parse::<usize>().ok())
                .map_or(0, |n| n.saturating_sub(1));
            let clip = clip(&mapping, index)?;
            let movie = self.movie(&clip.path).await?;
            return Ok((MEDIA_TYPE, mp4::init_segment(&movie.media_tracks())));
        }

        if let Some(captures) = self.segment_name.captures(file_name) {
            let number: usize = captures[1]
                .parse()
                .map_err(|_| error(404, format!("unknown file {file_name}")))?;

            if number == 0 {
                return Err(error(404, "no clip 0"));
            }

            return Ok((MEDIA_TYPE, self.media_segment(&mapping, number - 1).await?));
        }

        Err(error(404, format!("unknown file {file_name}")))
    }

    async fn master_playlist(&self, mapping: &Mapping, args: &str) -> Result<Vec<u8>, VodError> {
        let movie = self.movie(&mapping.clips[0].path).await?;
        let tracks = movie.media_tracks();
        let seconds = tracks
            .iter()
            .map(|t| t.duration() as f64 / t.timescale as f64)
            .fold(0.0, f64::max);
        let seconds = if seconds == 0.0 { 1.0 } else { seconds };
        let bytes: u64 = tracks
            .iter()
            .map(|t| t.sizes.iter().map(|s| *s as u64).sum::<u64>())
            .sum();
        let bandwidth = ((bytes as f64 * 8.0 / seconds).round() as u64).max(1);
        let mut attributes = vec![format!("BANDWIDTH={bandwidth}")];

        if let Some(video) = movie.video() {
            attributes.push(format!("RESOLUTION={}x{}", video.width, video.height));

            if video.duration() != 0 {
                let fps =
                    video.sample_count() as f64 * video.timescale as f64 / video.duration() as f64;
                attributes.push(format!("FRAME-RATE={fps:.3}"));
            }
        }

        let codecs: Vec<&str> = tracks.iter().map(|t| t.codec.as_str()).collect();
        attributes.push(format!("CODECS=\"{}\"", codecs.join(",")));
        let lines = [
            "#EXTM3U".to_string(),
            "#EXT-X-INDEPENDENT-SEGMENTS".to_string(),
            format!("#EXT-X-STREAM-INF:{}", attributes.join(",")),
            format!("index{}.m3u8{args}", track_suffix(&movie)),
        ];
        Ok(format!("{}\n", lines.join("\n")).into_bytes())
    }

    async fn media_playlist(&self, mapping: &Mapping, args: &str) -> Result<Vec<u8>, VodError> {
        let movie = self.movie(&mapping.clips[0].path).await?;
        Ok(media_playlist_text(mapping, &track_suffix(&movie), args).into_bytes())
    }

    async fn media_segment(&self, mapping: &Mapping, index: usize) -> Result<Vec<u8>, VodError> {
        let clip = clip(mapping, index)?.clone();
        let movie = self.movie(&clip.path).await?;
        let init_movie = if mapping.discontinuity {
            movie.clone()
        } else {
            self.movie(&mapping.clips[0].path).await?
        };
        // segments follow each other on one timeline, which matches the
        // playlist and the recording durations the web UI works with
        let base = mapping.clips[..index]
            .iter()
            .map(|c| c.duration_ms)
            .sum::<i64>() as f64
            / 1000.0;

        tokio::task::spawn_blocking(move || build_segment(&clip, index, &movie, &init_movie, base))
            .await
            .map_err(|e| error(500, format!("unable to build segment: {e}")))?
    }
}

fn clip(mapping: &Mapping, index: usize) -> Result<&Clip, VodError> {
    mapping
        .clips
        .get(index)
        .ok_or_else(|| error(404, format!("no clip {}", index + 1)))
}

pub fn media_playlist_text(mapping: &Mapping, suffix: &str, args: &str) -> String {
    let longest = mapping
        .clips
        .iter()
        .map(|c| c.duration_ms)
        .max()
        .unwrap_or(0) as f64
        / 1000.0;
    let mut lines = vec![
        "#EXTM3U".to_string(),
        format!("#EXT-X-TARGETDURATION:{}", (longest.ceil() as i64).max(1)),
        "#EXT-X-ALLOW-CACHE:YES".into(),
        "#EXT-X-PLAYLIST-TYPE:VOD".into(),
        "#EXT-X-VERSION:6".into(),
        "#EXT-X-MEDIA-SEQUENCE:1".into(),
        "#EXT-X-INDEPENDENT-SEGMENTS".into(),
    ];

    if !mapping.discontinuity {
        lines.push(format!("#EXT-X-MAP:URI=\"init{suffix}.mp4{args}\""));
    }

    for (number, clip) in mapping.clips.iter().enumerate().map(|(i, c)| (i + 1, c)) {
        if mapping.discontinuity {
            // each clip has its own init segment, so clips can differ
            if number > 1 {
                lines.push("#EXT-X-DISCONTINUITY".into());
            }

            lines.push(format!(
                "#EXT-X-MAP:URI=\"init-{number}{suffix}.mp4{args}\""
            ));
        }

        lines.push(format!("#EXTINF:{:.3},", clip.duration_ms as f64 / 1000.0));
        lines.push(format!("seg-{number}{suffix}.m4s{args}"));
    }

    lines.push("#EXT-X-ENDLIST".into());
    format!("{}\n", lines.join("\n"))
}

fn build_segment(
    clip: &Clip,
    index: usize,
    movie: &Movie,
    init_movie: &Movie,
    base: f64,
) -> Result<Vec<u8>, VodError> {
    let mut fragments = Vec::new();
    let mut start = time_origin(movie) + clip.start_ms as f64 / 1000.0;
    let duration = clip.duration_ms as f64 / 1000.0;

    if let (Some(video), Some(init_video)) = (movie.video(), init_movie.video())
        && let Some((fragment, moved_start)) =
            mp4::select_fragment(video, init_video, start, duration, base)
    {
        fragments.push(fragment);
        start = moved_start;
    }

    if let Some(init_audio) = init_movie.audio() {
        let mut audio = movie
            .audio()
            .and_then(|a| mp4::select_fragment(a, init_audio, start, duration, base))
            .map(|(fragment, _)| fragment);

        if audio
            .as_ref()
            .is_none_or(|a| seconds(a, init_audio) < duration / 2.0)
        {
            // browsers play only the time that every track of a segment
            // covers, so without audio for most of the clip, as when a
            // camera's audio clock jumped, the video would not play either
            if let Some(silence) = mp4::silent_fragment(init_audio, base, duration) {
                audio = Some(silence);
            }
        }

        if let Some(audio) = audio {
            fragments.push(audio);
        }
    }

    if fragments.is_empty() {
        return Err(error(404, format!("no media in {}", clip.path)));
    }

    mp4::media_segment(&clip.path, index as u32 + 1, &fragments).map_err(|e| match e {
        mp4::Mp4Error::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
            error(404, format!("recording not found: {}", clip.path))
        }
        other => error(
            500,
            format!("unable to read recording {}: {other}", clip.path),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::tests::{audio_track, video_track};

    fn mapping(discontinuity: bool) -> Mapping {
        Mapping {
            clips: vec![
                Clip {
                    path: "a.mp4".into(),
                    start_ms: 0,
                    duration_ms: 10000,
                },
                Clip {
                    path: "b.mp4".into(),
                    start_ms: 500,
                    duration_ms: 9500,
                },
            ],
            discontinuity,
            cacheable: true,
        }
    }

    #[test]
    fn parses_mappings() {
        let body = br#"{"cache": false, "discontinuity": false, "durations": [10000, 9500],
            "sequences": [{"clips": [{"type": "source", "path": "a.mp4"},
                                     {"type": "source", "path": "b.mp4", "clipFrom": 500}]}]}"#;
        let parsed = parse_mapping(body).unwrap();
        assert_eq!(parsed.clips, mapping(false).clips);
        assert!(!parsed.cacheable);
        assert!(!parsed.discontinuity);
    }

    #[test]
    fn rejects_bad_mappings() {
        assert_eq!(parse_mapping(b"nope").unwrap_err().status, 502);
        let mismatched = br#"{"durations": [1], "sequences": [{"clips": []}]}"#;
        assert_eq!(parse_mapping(mismatched).unwrap_err().status, 502);
        let empty = br#"{"durations": [], "sequences": [{"clips": []}]}"#;
        assert_eq!(parse_mapping(empty).unwrap_err().status, 404);
    }

    #[test]
    fn media_playlist() {
        let text = media_playlist_text(&mapping(false), "-v1-a1", "?x=1");
        assert_eq!(
            text,
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-ALLOW-CACHE:YES\n#EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXT-X-VERSION:6\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-MAP:URI=\"init-v1-a1.mp4?x=1\"\n#EXTINF:10.000,\nseg-1-v1-a1.m4s?x=1\n\
             #EXTINF:9.500,\nseg-2-v1-a1.m4s?x=1\n#EXT-X-ENDLIST\n"
        );
        let text = media_playlist_text(&mapping(true), "-v1", "");
        assert!(text.contains("#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init-2-v1.mp4\""));
    }

    #[test]
    fn silence_for_missing_audio() {
        let movie = Movie {
            path: "unused".into(),
            tracks: vec![video_track(1)],
        };
        let init = Movie {
            path: "unused".into(),
            tracks: vec![video_track(1), audio_track(1)],
        };
        let clip = Clip {
            path: "missing.mp4".into(),
            start_ms: 0,
            duration_ms: 1000,
        };
        // the video is read from the file, which is missing
        assert_eq!(
            build_segment(&clip, 0, &movie, &init, 0.0)
                .unwrap_err()
                .status,
            404
        );
        let audio_only = Movie {
            path: "unused".into(),
            tracks: vec![audio_track(1)],
        };
        let segment = build_segment(&clip, 0, &audio_only, &audio_only, 0.0).unwrap();
        assert!(segment.len() > 50);
    }
}
