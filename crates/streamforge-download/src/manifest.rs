use std::collections::BTreeMap;

use roxmltree::{Document, Node};
use streamforge_core::{Code, Error, Result, http::MAX_URL_BYTES, model::known_ext};
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub end: u64,
}
impl Range {
    pub fn bytes(self) -> u64 {
        self.end.saturating_sub(self.start).saturating_add(1)
    }
}

#[derive(Clone, Debug)]
pub struct Part {
    pub url: Url,
    pub range: Option<Range>,
}

#[derive(Debug)]
pub struct Track {
    pub parts: Vec<Part>,
    pub ext: &'static str,
}

pub enum Hls {
    Master {
        video: Option<Url>,
        audio: Option<Url>,
    },
    Media(Track),
}

fn invalid(message: &'static str) -> Error {
    Error::new(Code::UpstreamRejected, message)
}

fn join(base: &Url, relative: &str) -> Result<Url> {
    if relative.is_empty() || relative.len() > MAX_URL_BYTES {
        return Err(invalid("Invalid manifest URI"));
    }
    let url = base
        .join(relative)
        .map_err(|_| invalid("Invalid manifest URI"))?;
    if url.as_str().len() > MAX_URL_BYTES {
        return Err(invalid("Invalid manifest URI"));
    }
    Ok(url)
}

fn attributes(mut text: &str) -> Result<BTreeMap<&str, &str>> {
    let mut result = BTreeMap::new();
    while !text.is_empty() {
        let (key, after) = text
            .split_once('=')
            .ok_or_else(|| invalid("Malformed HLS attributes"))?;
        if key.is_empty() || key.contains(',') || result.len() >= 64 {
            return Err(invalid("Malformed HLS attributes"));
        }
        let (value, rest) = if let Some(after) = after.strip_prefix('"') {
            let (value, rest) = after
                .split_once('"')
                .ok_or_else(|| invalid("Malformed HLS quoted string"))?;
            (
                value,
                rest.strip_prefix(',')
                    .or_else(|| rest.is_empty().then_some(""))
                    .ok_or_else(|| invalid("Malformed HLS attributes"))?,
            )
        } else {
            after.split_once(',').unwrap_or((after, ""))
        };
        if result.insert(key, value).is_some() {
            return Err(invalid("Duplicate HLS attribute"));
        }
        text = rest;
    }
    Ok(result)
}

fn hls_range(text: &str, implied: Option<u64>) -> Result<Range> {
    let (length, offset) = text
        .split_once('@')
        .map_or((text, None), |(n, o)| (n, Some(o)));
    let length: u64 = length
        .parse()
        .map_err(|_| invalid("Invalid HLS byte range"))?;
    let start = match offset {
        Some(value) => value
            .parse()
            .map_err(|_| invalid("Invalid HLS byte range offset"))?,
        None => implied.ok_or_else(|| {
            invalid("Implicit HLS byte range lacks a preceding same-resource range")
        })?,
    };
    let end = start
        .checked_add(
            length
                .checked_sub(1)
                .ok_or_else(|| invalid("Empty HLS byte range"))?,
        )
        .filter(|&n| n < u64::MAX)
        .ok_or_else(|| invalid("HLS byte range overflow"))?;
    Ok(Range { start, end })
}

pub fn hls(text: &str, base: &Url, max: usize, audio_only: bool) -> Result<Hls> {
    let text = text.trim_start_matches('\u{feff}');
    if text.lines().next().map(str::trim) != Some("#EXTM3U") {
        return Err(invalid("Invalid HLS playlist"));
    }
    let mut renditions = Vec::new();
    let mut variants = Vec::new();
    let mut variant = None;
    let mut range = None;
    let mut parts: Vec<Part> = Vec::new();
    let mut previous_media: Option<Part> = None;
    let mut has_map = false;
    let mut complete = false;
    let mut discontinuity_sequence = None;
    let mut uri_bytes = 0usize;
    for line in text
        .lines()
        .map(str::trim)
        .skip(1)
        .filter(|s| !s.is_empty())
    {
        if line == "#EXT-X-ENDLIST" {
            complete = true;
            continue;
        }
        if let Some(value) = line.strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:") {
            let number = value
                .parse::<u64>()
                .map_err(|_| invalid("Invalid HLS discontinuity sequence"))?;
            if previous_media.is_some() || discontinuity_sequence.replace(number).is_some() {
                return Err(invalid("Duplicate or misplaced HLS discontinuity sequence"));
            }
            continue;
        }
        if matches!(line, "#EXT-X-I-FRAMES-ONLY" | "#EXT-X-DISCONTINUITY") {
            return Err(Error::unsupported(
                "HLS I-frame or discontinuous playlists are not supported",
            ));
        }
        if line.starts_with("#EXT-X-PART:") || line.starts_with("#EXT-X-SKIP:") {
            return Err(Error::unsupported(
                "Partial or delta HLS playlists are not supported",
            ));
        }
        if let Some(m) = line
            .strip_prefix("#EXT-X-KEY:")
            .or_else(|| line.strip_prefix("#EXT-X-SESSION-KEY:"))
        {
            if attributes(m)?.get("METHOD") != Some(&"NONE") {
                return Err(Error::new(
                    Code::AccessRestricted,
                    "Encrypted HLS is not supported",
                ));
            }
            continue;
        }
        if let Some(line) = line.strip_prefix("#EXT-X-MEDIA:") {
            if renditions.len() >= 256 {
                return Err(Error::limit("Too many HLS renditions"));
            }
            let attrs = attributes(line)?;
            if attrs.get("TYPE") == Some(&"AUDIO")
                && let (Some(group), Some(uri)) = (attrs.get("GROUP-ID"), attrs.get("URI"))
            {
                renditions.push((*group, *uri, attrs.get("DEFAULT") == Some(&"YES")));
            }
            continue;
        }
        if let Some(line) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            if variants.len() >= 256 || variant.is_some() {
                return Err(invalid("Invalid HLS variants"));
            }
            let attrs = attributes(line)?;
            let bitrate = attrs
                .get("BANDWIDTH")
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or_else(|| invalid("HLS variant lacks bandwidth"))?;
            variant = Some((bitrate, attrs.get("AUDIO").copied()));
            continue;
        }
        if let Some(line) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = attributes(line)?;
            if has_map || !parts.is_empty() {
                return Err(Error::unsupported(
                    "HLS with changing initialization segments is not supported",
                ));
            }
            let url = join(
                base,
                attrs
                    .get("URI")
                    .ok_or_else(|| invalid("HLS initialization lacks a URI"))?,
            )?;
            let range = attrs
                .get("BYTERANGE")
                .map(|v| hls_range(v, Some(0)))
                .transpose()?;
            add_part(&mut parts, &mut uri_bytes, Part { url, range }, max)?;
            has_map = true;
            continue;
        }
        if let Some(line) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            if range.replace(line).is_some() {
                return Err(invalid("Duplicate HLS byte range"));
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some((bandwidth, group)) = variant.take() {
            variants.push((bandwidth, group, line));
        } else {
            let url = join(base, line)?;
            let implied = previous_media
                .as_ref()
                .filter(|p| p.url == url)
                .and_then(|p| p.range)
                .and_then(|r| r.end.checked_add(1));
            let part = Part {
                url,
                range: range.take().map(|r| hls_range(r, implied)).transpose()?,
            };
            previous_media = Some(part.clone());
            add_part(&mut parts, &mut uri_bytes, part, max)?;
        }
    }
    if variant.is_some() || range.is_some() {
        return Err(invalid("Incomplete HLS playlist"));
    }
    if !variants.is_empty() {
        if !parts.is_empty() {
            return Err(invalid("Mixed HLS master and media playlist"));
        }
        let (_, group, location) = variants
            .into_iter()
            .max_by_key(|(bw, _, _)| *bw)
            .ok_or_else(|| invalid("No HLS variant"))?;
        let audio = group
            .and_then(|group| {
                renditions
                    .into_iter()
                    .filter(|r| r.0 == group)
                    .max_by_key(|r| r.2)
            })
            .map(|r| join(base, r.1))
            .transpose()?;
        let video = if audio_only && audio.is_some() {
            None
        } else {
            Some(join(base, location)?)
        };
        return Ok(Hls::Master { video, audio });
    }
    if !complete || parts.len() <= usize::from(has_map) {
        return Err(Error::unsupported(
            "Only complete HLS VOD playlists are supported",
        ));
    }
    let ext = if has_map {
        "mp4"
    } else {
        parts[0]
            .url
            .path()
            .rsplit_once('.')
            .and_then(|(_, e)| known_ext(e))
            .unwrap_or("ts")
    };
    Ok(Hls::Media(Track { parts, ext }))
}

fn add_part(parts: &mut Vec<Part>, uri_bytes: &mut usize, part: Part, max: usize) -> Result<()> {
    *uri_bytes = uri_bytes.saturating_add(part.url.as_str().len());
    if parts.len() >= max || *uri_bytes > 8 * 1024 * 1024 {
        return Err(Error::limit("Manifest has too many segments or URI bytes"));
    }
    parts.push(part);
    Ok(())
}

pub fn dash(text: &str, base: &Url, max: usize, audio_only: bool) -> Result<Vec<Track>> {
    let doc = Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: 200_000,
            ..Default::default()
        },
    )
    .map_err(|_| invalid("Invalid DASH XML"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "MPD" {
        return Err(invalid("Invalid DASH MPD"));
    }
    if root.attribute("type").is_some_and(|kind| kind != "static") {
        return Err(Error::unsupported(
            "Dynamic DASH manifests are not supported",
        ));
    }
    if doc
        .descendants()
        .any(|e| node_named(e, "ContentProtection"))
    {
        return Err(Error::new(
            Code::AccessRestricted,
            "Protected DASH is not supported",
        ));
    }
    let mut periods = children(root, "Period");
    let period = periods
        .next()
        .ok_or_else(|| invalid("DASH manifest has no Period"))?;
    if periods.next().is_some() {
        return Err(Error::unsupported("Multi-period DASH is not supported"));
    }
    let mut best_video = None;
    let mut best_audio = None;
    let mut best_other = None;
    for adaptation in children(period, "AdaptationSet") {
        for representation in children(adaptation, "Representation") {
            let mime = representation
                .attribute("mimeType")
                .or_else(|| adaptation.attribute("mimeType"))
                .unwrap_or_default();
            let kind = representation
                .attribute("contentType")
                .or_else(|| adaptation.attribute("contentType"))
                .unwrap_or_else(|| mime.split('/').next().unwrap_or_default());
            let bw = representation
                .attribute("bandwidth")
                .and_then(|b| b.parse::<u64>().ok())
                .unwrap_or_default();
            let candidate = (bw, adaptation, representation);
            let best = match kind {
                "video" => &mut best_video,
                "audio" => &mut best_audio,
                "" | "application" => &mut best_other,
                _ => continue,
            };
            if best.is_none_or(|(existing, _, _)| bw > existing) {
                *best = Some(candidate);
            }
        }
    }
    let mut selected = Vec::new();
    if !audio_only && let Some(v) = best_video {
        selected.push(v);
    }
    if let Some(a) = best_audio {
        selected.push(a);
    }
    if selected.is_empty()
        && let Some(other) = best_other
    {
        selected.push(other);
    }
    if selected.is_empty() {
        return Err(Error::unsupported("No suitable DASH representation"));
    }
    let mut result = Vec::new();
    let mut used = 0usize;
    for (_, adaptation, representation) in selected {
        let track = dash_track(
            [root, period, adaptation, representation],
            base,
            max.saturating_sub(used),
        )?;
        used += track.parts.len();
        result.push(track);
    }
    Ok(result)
}

fn node_named(node: Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

fn children<'a, 'input>(
    node: Node<'a, 'input>,
    name: &'static str,
) -> impl Iterator<Item = Node<'a, 'input>> {
    node.children().filter(move |&n| node_named(n, name))
}

fn one<'a, 'input>(node: Node<'a, 'input>, name: &'static str) -> Option<Node<'a, 'input>> {
    children(node, name).next()
}

fn xml_range(raw: &str) -> Result<Range> {
    let (start, end) = raw
        .split_once('-')
        .ok_or_else(|| invalid("Invalid DASH byte range"))?;
    let start = start
        .parse()
        .map_err(|_| invalid("Invalid DASH byte range"))?;
    let end = end
        .parse()
        .map_err(|_| invalid("Invalid DASH byte range"))?;
    if start > end || end == u64::MAX {
        return Err(invalid("Invalid DASH byte range"));
    }
    Ok(Range { start, end })
}

fn dash_track(nodes: [Node<'_, '_>; 4], location: &Url, max: usize) -> Result<Track> {
    let [root, period, adaptation, rep] = nodes;
    let mut base = location.clone();
    for n in nodes {
        if let Some(relative) = one(n, "BaseURL").and_then(|n| n.text()).map(str::trim) {
            base = join(&base, relative)?;
        }
    }
    let mime = rep
        .attribute("mimeType")
        .or_else(|| adaptation.attribute("mimeType"))
        .unwrap_or_default();
    let ext = match mime {
        "audio/mp4" => "m4a",
        "video/webm" | "audio/webm" => "webm",
        _ => "mp4",
    };
    let mut parts = Vec::new();
    let mut uri_bytes = 0usize;
    let mut add = |part| add_part(&mut parts, &mut uri_bytes, part, max);
    let list = nodes.iter().rev().find_map(|n| one(*n, "SegmentList"));
    let templates: Vec<_> = nodes
        .iter()
        .rev()
        .filter_map(|n| one(*n, "SegmentTemplate"))
        .collect();
    if let Some(list) = list {
        if !templates.is_empty() {
            return Err(Error::unsupported("Mixed DASH addressing is not supported"));
        }
        if let Some(init) = one(list, "Initialization") {
            add(Part {
                url: init
                    .attribute("sourceURL")
                    .map(|u| join(&base, u))
                    .transpose()?
                    .unwrap_or_else(|| base.clone()),
                range: init.attribute("range").map(xml_range).transpose()?,
            })?;
        }
        let mut count = 0;
        for seg in children(list, "SegmentURL") {
            if seg.attribute("index").is_some() || seg.attribute("indexRange").is_some() {
                return Err(Error::unsupported(
                    "DASH SegmentList index ranges are not supported",
                ));
            }
            let url = seg
                .attribute("media")
                .map(|u| join(&base, u))
                .transpose()?
                .unwrap_or_else(|| base.clone());
            add(Part {
                url,
                range: seg.attribute("mediaRange").map(xml_range).transpose()?,
            })?;
            count += 1;
        }
        if count == 0 {
            return Err(invalid("Empty DASH SegmentList"));
        }
    } else if !templates.is_empty() {
        let attr = |name| templates.iter().find_map(|n| n.attribute(name));
        let template = attr("media").ok_or_else(|| invalid("DASH media template is missing"))?;
        let scale = parse_attr(attr("timescale"), 1)?;
        let start = parse_attr(attr("startNumber"), 1)?;
        let offset = parse_attr(attr("presentationTimeOffset"), 0)?;
        if scale == 0 {
            return Err(invalid("DASH timescale must be positive"));
        }
        let rep_id = rep.attribute("id").unwrap_or_default();
        let bandwidth = parse_attr(rep.attribute("bandwidth"), 0)?;
        let url_for =
            |pattern, number, time| join(&base, &expand(pattern, rep_id, bandwidth, number, time)?);
        if let Some(init) = attr("initialization") {
            add(Part {
                url: url_for(init, start, offset)?,
                range: None,
            })?;
        }
        let duration = period
            .attribute("duration")
            .or_else(|| root.attribute("mediaPresentationDuration"))
            .and_then(iso_duration)
            .map(|d| (d * scale as f64).ceil())
            .filter(|d| d.is_finite() && *d >= 1.0 && *d < (u64::MAX / 2) as f64)
            .map(|d| d as u64);
        let mut number = start;
        if let Some(timeline) = templates.iter().find_map(|n| one(*n, "SegmentTimeline")) {
            let mut cursor = 0u64;
            let mut segments = children(timeline, "S").peekable();
            while let Some(s) = segments.next() {
                let t = parse_attr(s.attribute("t"), cursor)?;
                let d = parse_attr(s.attribute("d"), 0)?;
                if d == 0 || t < cursor {
                    return Err(invalid("Invalid DASH SegmentTimeline"));
                }
                let repeats = s
                    .attribute("r")
                    .unwrap_or("0")
                    .parse::<i64>()
                    .map_err(|_| invalid("Invalid DASH repeat count"))?;
                let count = if repeats == -1 {
                    let end = segments
                        .peek()
                        .and_then(|n| n.attribute("t"))
                        .map(|x| parse_attr(Some(x), 0))
                        .transpose()?
                        .or_else(|| duration.and_then(|v| v.checked_add(offset)))
                        .filter(|&end| end > t)
                        .ok_or_else(|| Error::unsupported("Unbounded DASH timeline repeat"))?;
                    (end - t).div_ceil(d)
                } else {
                    u64::try_from(repeats)
                        .ok()
                        .and_then(|r| r.checked_add(1))
                        .ok_or_else(|| invalid("Invalid DASH repeat count"))?
                };
                if count > max as u64 {
                    return Err(Error::limit("Too many DASH segments"));
                }
                cursor = t;
                for _ in 0..count {
                    add(Part {
                        url: url_for(template, number, cursor)?,
                        range: None,
                    })?;
                    cursor = cursor
                        .checked_add(d)
                        .ok_or_else(|| invalid("DASH time overflows"))?;
                    number = number
                        .checked_add(1)
                        .ok_or_else(|| invalid("DASH segment number overflows"))?;
                }
            }
        } else {
            let step = parse_attr(attr("duration"), 0)?;
            let period_duration = duration.ok_or_else(|| {
                Error::unsupported("DASH template has no bounded period duration")
            })?;
            if step == 0 {
                return Err(invalid("DASH template duration must be positive"));
            }
            for i in 0..period_duration.div_ceil(step).min(max as u64 + 1) {
                let t = i
                    .checked_mul(step)
                    .ok_or_else(|| invalid("DASH segment time overflows"))?;
                add(Part {
                    url: url_for(template, number, t)?,
                    range: None,
                })?;
                number = number
                    .checked_add(1)
                    .ok_or_else(|| invalid("DASH segment number overflows"))?;
            }
        }
        if number == start {
            return Err(invalid("Empty DASH SegmentTemplate"));
        }
    } else if base != *location && !base.path().ends_with('/') {
        // The entire representation must be a self-contained file; no separate index fetch.
        add(Part {
            url: base,
            range: None,
        })?;
    } else {
        return Err(Error::unsupported(
            "DASH representation lacks supported segment addressing",
        ));
    }
    Ok(Track { parts, ext })
}

fn parse_attr(raw: Option<&str>, default: u64) -> Result<u64> {
    raw.map(|s| {
        s.parse()
            .map_err(|_| invalid("Invalid DASH integer attribute"))
    })
    .transpose()
    .map(|n| n.unwrap_or(default))
}

fn iso_duration(input: &str) -> Option<f64> {
    let mut remaining = input.strip_prefix("PT")?;
    let mut result = 0.0;
    for (unit, multiplier) in [('H', 3_600.0), ('M', 60.0), ('S', 1.0)] {
        if let Some((amount, tail)) = remaining.split_once(unit) {
            let n = amount.parse::<f64>().ok()?;
            if !n.is_finite() || n < 0.0 {
                return None;
            }
            result += multiplier * n;
            remaining = tail;
        }
    }
    remaining.is_empty().then_some(result)
}

fn expand(pattern: &str, id: &str, bandwidth: u64, number: u64, time: u64) -> Result<String> {
    let mut result = String::new();
    let mut rest = pattern;
    while let Some((prefix, suffix)) = rest.split_once('$') {
        result.push_str(prefix);
        let (parameter, tail) = suffix
            .split_once('$')
            .ok_or_else(|| invalid("Invalid DASH template token"))?;
        rest = tail;
        if parameter.is_empty() {
            result.push('$');
            continue;
        }
        if parameter == "RepresentationID" {
            if id.is_empty()
                || id.len() > 256
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            {
                return Err(invalid("Invalid DASH representation id"));
            }
            result.push_str(id);
            continue;
        }
        let (name, width) = if let Some((name, spec)) = parameter.split_once('%') {
            let width = spec
                .strip_suffix('d')
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|w| *w <= 20)
                .ok_or_else(|| invalid("Invalid DASH numeric template width"))?;
            (name, width)
        } else {
            (parameter, 0)
        };
        let value = match name {
            "Bandwidth" => bandwidth,
            "Number" => number,
            "Time" => time,
            _ => return Err(Error::unsupported("Unsupported DASH template token")),
        };
        result.push_str(&format!("{value:0width$}"));
        if result.len() > MAX_URL_BYTES {
            return Err(Error::limit("DASH template URI is too long"));
        }
    }
    result.push_str(rest);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hls_vod_ranges_and_encryption() {
        let base = Url::parse("https://cdn.example/a/index.m3u8").unwrap();
        let doc = "#EXTM3U\n#EXT-X-MAP:URI=\"file.mp4\",BYTERANGE=\"2@0\"\n#EXT-X-BYTERANGE:4@2\nfile.mp4\n#EXT-X-BYTERANGE:3\nfile.mp4\n#EXT-X-ENDLIST";
        let Hls::Media(track) = hls(doc, &base, 5, false).unwrap() else {
            panic!("expected media")
        };
        assert_eq!(track.parts[2].range, Some(Range { start: 6, end: 8 }));
        assert!(
            hls(
                &doc.replace("#EXT-X-MAP", "#EXT-X-KEY:METHOD=AES-128\n#EXT-X-MAP"),
                &base,
                5,
                false
            )
            .is_err()
        );
    }
    #[test]
    fn dash_template_timeline_and_repeat_limit() {
        let base = Url::parse("https://cdn.example/a/file.mpd").unwrap();
        let xml = r#"<MPD type="static"><Period duration="PT6S"><AdaptationSet mimeType="video/mp4">
        <SegmentTemplate timescale="1" media="$RepresentationID$-$Number%03d$-$Time$.m4s" initialization="init.mp4">
        <SegmentTimeline><S t="0" d="2" r="-1"/></SegmentTimeline></SegmentTemplate>
        <Representation id="test" bandwidth="100"/></AdaptationSet></Period></MPD>"#;
        let tracks = dash(xml, &base, 4, false).unwrap();
        assert_eq!(tracks[0].parts[3].url.path(), "/a/test-003-4.m4s");
        assert!(dash(xml, &base, 3, false).is_err());
        assert!(
            dash(
                &xml.replace("<Period ", "<ContentProtection/><Period "),
                &base,
                4,
                false
            )
            .is_err()
        );
    }
}
