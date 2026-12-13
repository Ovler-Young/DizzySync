use super::Downloader;
use crate::archive::{filetime_from_http_date, set_file_times};
use crate::metadata::{extract_year_from_date, normalize_date};
use crate::types::{DiscInfo, Track};
use anyhow::Result;
use id3::TagLike;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

impl Downloader {
    pub(super) async fn download_tracks_for_format(
        &self,
        disc_info: &DiscInfo,
        format: &str,
        album_dir: &Path,
    ) -> Result<()> {
        if format == "FLAC" {
            warn!(
                "FLAC 格式暂不支持通过 API 下载，请前往 https://www.dizzylab.net/d/{}/ 手动下载 - {}",
                disc_info.id, disc_info.title
            );
            return Ok(());
        }

        if disc_info.tracks.is_empty() {
            warn!("专辑 {} 没有曲目信息，跳过格式 {}", disc_info.title, format);
            return Ok(());
        }

        let target_dir = album_dir.to_path_buf();
        std::fs::create_dir_all(&target_dir)?;

        let ext = format_to_extension(format);
        info!(
            "下载格式 {} ({} 首曲目) - {}",
            format,
            disc_info.tracks.len(),
            disc_info.title
        );

        for (idx, track) in disc_info.tracks.iter().enumerate() {
            let track_num = idx + 1;
            let file_name = format!(
                "{} {}.{}",
                track_num,
                self.sanitize_filename(&track.title),
                ext
            );
            let file_path = target_dir.join(&file_name);

            let cover_path = cover_path_for_disc(disc_info, album_dir);

            if self.config.behavior.skip_existing && file_path.exists() {
                if file_has_dizzylab_tag(&file_path, &disc_info.id, format) {
                    debug!("已有完整标签，跳过: {}", file_name);
                    continue;
                }
                // File exists but lacks our tags (e.g. old download) — re-tag only.
                debug!("文件已存在但缺少标签，补写标签: {}", file_name);
                let saved_mtime = std::fs::metadata(&file_path)
                    .ok()
                    .and_then(|m| m.modified().ok());
                if let Err(e) = write_mp3_tags(
                    &file_path,
                    disc_info,
                    track,
                    track_num as u32,
                    disc_info.tracks.len() as u32,
                    &cover_path,
                    format,
                ) {
                    warn!("写入ID3标签失败 {}: {}", file_name, e);
                } else if let Some(ft) = saved_mtime {
                    if let Err(e) = set_file_times(&file_path, ft) {
                        warn!("还原MP3时间戳失败 {}: {}", file_name, e);
                    }
                }
                continue;
            }

            // File does not exist — fetch CDN URL and download.
            let cdn_url = match self
                .client
                .get_track_download_url(&disc_info.id, &track.id, format, &self.token)
                .await
            {
                Ok(url) => url,
                Err(e) => {
                    warn!("获取曲目 {} 下载链接失败: {}", track.title, e);
                    continue;
                }
            };

            let last_modified = match self.client.stream_to_file(&cdn_url, &file_path).await {
                Ok(lm) => lm,
                Err(e) => {
                    warn!("下载曲目 {} 失败: {}", track.title, e);
                    continue;
                }
            };

            if let Err(e) = write_mp3_tags(
                &file_path,
                disc_info,
                track,
                track_num as u32,
                disc_info.tracks.len() as u32,
                &cover_path,
                format,
            ) {
                warn!("写入ID3标签失败 {}: {}", file_name, e);
            }

            // Set timestamp AFTER tag write, since tag write resets mtime.
            if let Some(date_str) = &last_modified {
                if let Some(ft) = filetime_from_http_date(date_str) {
                    if let Err(e) = set_file_times(&file_path, ft) {
                        warn!("设置文件时间戳失败 {}: {}", file_name, e);
                    }
                }
            }

            debug!("已保存: {}", file_name);
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        }

        Ok(())
    }
}

fn format_to_extension(format: &str) -> &str {
    match format {
        "128" | "320" => "mp3",
        "FLAC" => "flac",
        _ => "bin",
    }
}

/// Parse a Dizzylab release_date string into an id3::Timestamp.
/// Delegates normalization to `metadata::normalize_date` (→ "YYYY-MM-DD").
fn parse_release_date(date_str: &str) -> Option<id3::Timestamp> {
    let iso = normalize_date(date_str);
    let mut parts = iso.splitn(3, '-');
    let year = parts.next()?.parse::<i32>().ok()?;
    let month = parts.next().and_then(|s| s.parse::<u8>().ok());
    let day = parts.next().and_then(|s| s.parse::<u8>().ok());
    Some(id3::Timestamp {
        year,
        month,
        day,
        hour: None,
        minute: None,
        second: None,
    })
}

fn file_has_dizzylab_tag(file_path: &Path, disc_id: &str, format: &str) -> bool {
    let Ok(tag) = id3::Tag::read_from_path(file_path) else {
        return false;
    };
    let mut has_id = false;
    let mut bitrate_ok = true; // pass if BITRATE frame absent (old file)
    for t in tag.extended_texts() {
        if t.description == "DIZZYLAB_ID" {
            has_id = t.value == disc_id;
        }
        if t.description == "BITRATE" {
            bitrate_ok = t.value == format;
        }
    }
    has_id && bitrate_ok
}

fn cover_path_for_disc(disc_info: &DiscInfo, album_dir: &Path) -> std::path::PathBuf {
    let ext = if disc_info.cover.contains(".png") {
        "png"
    } else if disc_info.cover.contains(".webp") {
        "webp"
    } else {
        "jpg"
    };
    album_dir.join(format!("cover.{ext}"))
}

// ── FLAC / Vorbis Comment helpers ────────────────────────────────────────────

impl Downloader {
    /// Write Vorbis Comments (and optional cover art) to every `.flac` file in
    /// `album_dir`, matching each file to its track in `disc_info.tracks` by
    /// leading track number, normalized title, and natural filename order.
    /// Files that already carry a valid `DIZZYLAB_ID` tag are skipped when
    /// `skip_existing` is enabled.
    pub(super) fn tag_flac_files(&self, disc_info: &DiscInfo, album_dir: &Path) {
        if disc_info.tracks.is_empty() {
            return;
        }

        let flac_files: Vec<PathBuf> = match std::fs::read_dir(album_dir) {
            Ok(entries) => entries
                .flatten()
                .filter(|entry| {
                    entry
                        .path()
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("flac"))
                })
                .map(|entry| entry.path())
                .collect(),
            Err(_) => return,
        };

        if flac_files.is_empty() {
            return;
        }

        let matched = match_flac_files_to_tracks(&flac_files, &disc_info.tracks);
        let cover_path = cover_path_for_disc(disc_info, album_dir);
        let total_tracks = disc_info.tracks.len() as u32;

        for (file_path, track, track_num) in &matched {
            if self.config.behavior.skip_existing
                && file_has_dizzylab_flac_tag(file_path, &disc_info.id)
            {
                debug!("FLAC已有完整标签，跳过: {}", file_path.display());
                continue;
            }

            // Save mtime before tag write so we can restore it afterwards.
            let saved_mtime = std::fs::metadata(file_path)
                .ok()
                .and_then(|meta| meta.modified().ok());

            if let Err(err) = write_flac_tags(
                file_path,
                disc_info,
                track,
                *track_num,
                total_tracks,
                &cover_path,
            ) {
                warn!("写入FLAC标签失败 {}: {}", file_path.display(), err);
            } else {
                debug!("已写入FLAC标签: {}", file_path.display());
                if let Some(ft) = saved_mtime {
                    if let Err(err) = set_file_times(file_path, ft) {
                        warn!("还原FLAC时间戳失败 {}: {}", file_path.display(), err);
                    }
                }
            }
        }

        info!(
            "FLAC标签写入完成 ({} 个文件) - {}",
            matched.len(),
            disc_info.title
        );
    }
}

/// Compare two strings in natural numeric order (`"2"` before `"10"`), comparing
/// non-digit text ASCII case-insensitively and falling back to raw lexical order
/// to ensure a strict total order.
fn natural_cmp(left: &str, right: &str) -> Ordering {
    let mut left_rest = left;
    let mut right_rest = right;

    while !left_rest.is_empty() && !right_rest.is_empty() {
        let left_is_digit = left_rest.as_bytes()[0].is_ascii_digit();
        let right_is_digit = right_rest.as_bytes()[0].is_ascii_digit();

        if left_is_digit && right_is_digit {
            let left_end = left_rest
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(left_rest.len());
            let right_end = right_rest
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(right_rest.len());

            let left_num = left_rest[..left_end].trim_start_matches('0');
            let right_num = right_rest[..right_end].trim_start_matches('0');

            match left_num
                .len()
                .cmp(&right_num.len())
                .then_with(|| left_num.cmp(right_num))
            {
                Ordering::Equal => {
                    left_rest = &left_rest[left_end..];
                    right_rest = &right_rest[right_end..];
                }
                non_eq => return non_eq,
            }
        } else {
            let Some(left_ch) = left_rest.chars().next() else {
                break;
            };
            let Some(right_ch) = right_rest.chars().next() else {
                break;
            };
            match left_ch
                .to_ascii_lowercase()
                .cmp(&right_ch.to_ascii_lowercase())
            {
                Ordering::Equal => {
                    left_rest = &left_rest[left_ch.len_utf8()..];
                    right_rest = &right_rest[right_ch.len_utf8()..];
                }
                non_eq => return non_eq,
            }
        }
    }

    left_rest
        .len()
        .cmp(&right_rest.len())
        .then_with(|| left.cmp(right))
}

fn natural_cmp_paths(left: &Path, right: &Path) -> Ordering {
    let left_name = left
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let right_name = right
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    natural_cmp(left_name, right_name).then_with(|| left.cmp(right))
}

/// Extract a leading 1-based track number in `1..=max_track` from a filename stem.
/// Accepts stems like `"1 脉"`, `"10.foo"`, `"02 - bar"`, `"03_baz"`, or `"6 "`/`"06"`.
fn parse_leading_track_number(path: &Path, max_track: usize) -> Option<usize> {
    let stem = path.file_stem()?.to_str()?.trim();
    let digit_end = stem
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(stem.len());
    if digit_end == 0 {
        return None;
    }
    if digit_end < stem.len() {
        let next = stem[digit_end..].chars().next()?;
        if !(next.is_whitespace() || matches!(next, '.' | '-' | '_' | ')')) {
            return None;
        }
    }
    let num = stem[..digit_end].parse::<usize>().ok()?;
    (1..=max_track).contains(&num).then_some(num)
}

fn normalize_match_title(input: &str) -> String {
    input
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Match local `.flac` files to `tracks` without falling prey to ASCII
/// lexicographical sorting (`"10"` before `"2"`):
///   1. Unique leading track-number prefix in `1..=tracks.len()`.
///   2. Unique exact normalized title match for remaining unmatched files/tracks.
///   3. Natural-filename-order positional fallback for any remaining files/tracks.
fn match_flac_files_to_tracks<'a>(
    flac_files: &'a [PathBuf],
    tracks: &'a [Track],
) -> Vec<(&'a PathBuf, &'a Track, u32)> {
    if flac_files.is_empty() || tracks.is_empty() {
        return Vec::new();
    }

    let mut ordered: Vec<&'a PathBuf> = flac_files.iter().collect();
    ordered.sort_by(|left, right| natural_cmp_paths(left, right));

    let mut file_matched = vec![false; ordered.len()];
    let mut track_matched = vec![false; tracks.len()];
    let mut pairs: Vec<(&'a PathBuf, &'a Track, u32)> = Vec::new();

    // Pass 1: unique leading track-number prefix.
    let parsed_nums: Vec<Option<usize>> = ordered
        .iter()
        .map(|path| parse_leading_track_number(path, tracks.len()))
        .collect();
    let mut num_counts: HashMap<usize, usize> = HashMap::new();
    for num in parsed_nums.iter().flatten() {
        *num_counts.entry(*num).or_insert(0) += 1;
    }
    for (file_idx, num_opt) in parsed_nums.iter().enumerate() {
        let Some(num) = *num_opt else {
            continue;
        };
        if num_counts.get(&num) != Some(&1) {
            continue;
        }
        let track_idx = num - 1;
        file_matched[file_idx] = true;
        track_matched[track_idx] = true;
        pairs.push((ordered[file_idx], &tracks[track_idx], num as u32));
    }

    // Pass 2: unique exact normalized title match among remaining files & tracks.
    let mut track_by_title: HashMap<String, Option<usize>> = HashMap::new();
    for (track_idx, track) in tracks.iter().enumerate() {
        if track_matched[track_idx] {
            continue;
        }
        let key = normalize_match_title(&track.title);
        if key.is_empty() {
            continue;
        }
        track_by_title
            .entry(key)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(track_idx));
    }
    for (file_idx, path) in ordered.iter().enumerate() {
        if file_matched[file_idx] {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        let key = normalize_match_title(stem);
        let Some(Some(track_idx)) = track_by_title.get(&key).copied() else {
            continue;
        };
        if track_matched[track_idx] {
            continue;
        }
        file_matched[file_idx] = true;
        track_matched[track_idx] = true;
        pairs.push((path, &tracks[track_idx], (track_idx + 1) as u32));
    }

    // Pass 3: natural-sorted positional fallback for any remaining unmatched items.
    let remaining_files = ordered
        .iter()
        .enumerate()
        .filter(|(idx, _)| !file_matched[*idx])
        .map(|(_, path)| *path);
    let remaining_tracks = tracks
        .iter()
        .enumerate()
        .filter(|(idx, _)| !track_matched[*idx]);
    for (path, (track_idx, track)) in remaining_files.zip(remaining_tracks) {
        pairs.push((path, track, (track_idx + 1) as u32));
    }

    pairs.sort_by_key(|(_, _, track_num)| *track_num);
    pairs
}

fn file_has_dizzylab_flac_tag(file_path: &Path, disc_id: &str) -> bool {
    let Ok(tag) = metaflac::Tag::read_from_path(file_path) else {
        return false;
    };
    let Some(vc) = tag.vorbis_comments() else {
        return false;
    };
    vc.get("DIZZYLAB_ID")
        .and_then(|v| v.first())
        .map(|v| v == disc_id)
        .unwrap_or(false)
}

fn write_flac_tags(
    file_path: &Path,
    disc_info: &DiscInfo,
    track: &Track,
    track_num: u32,
    total_tracks: u32,
    cover_path: &Path,
) -> Result<()> {
    let mut tag = metaflac::Tag::read_from_path(file_path).unwrap_or_else(|_| metaflac::Tag::new());

    {
        let vc = tag.vorbis_comments_mut();
        vc.set_title(vec![track.title.clone()]);
        vc.set_album(vec![disc_info.title.clone()]);

        let artist = if track.authers.is_empty() {
            disc_info.label.clone()
        } else {
            track.authers.clone()
        };
        vc.set_artist(vec![artist]);
        vc.set("ALBUMARTIST", vec![disc_info.label.clone()]);

        vc.set_track(track_num);
        vc.set("TRACKTOTAL", vec![total_tracks.to_string()]);

        if let Some(date_str) = disc_info.release_date.as_deref() {
            let iso = normalize_date(date_str);
            vc.set("DATE", vec![iso]);
            if let Some(year) = extract_year_from_date(date_str) {
                vc.set("YEAR", vec![year.to_string()]);
            }
        }

        if !disc_info.tags.is_empty() {
            vc.set_genre(disc_info.tags.clone());
        }

        vc.set("DIZZYLAB_ID", vec![disc_info.id.clone()]);
        vc.set("BITRATE", vec!["FLAC".to_string()]);
    }

    if cover_path.exists() {
        if let Ok(data) = std::fs::read(cover_path) {
            let mime_type = if cover_path.extension().and_then(|e| e.to_str()) == Some("png") {
                "image/png".to_string()
            } else {
                "image/jpeg".to_string()
            };
            tag.remove_blocks(metaflac::BlockType::Picture);
            let mut pic = metaflac::block::Picture::new();
            pic.mime_type = mime_type;
            pic.picture_type = metaflac::block::PictureType::CoverFront;
            pic.data = data;
            tag.push_block(metaflac::Block::Picture(pic));
        }
    }

    tag.write_to_path(file_path)?;
    Ok(())
}

// ── MP3 / ID3 helpers ─────────────────────────────────────────────────────────

fn write_mp3_tags(
    file_path: &Path,
    disc_info: &DiscInfo,
    track: &Track,
    track_num: u32,
    total_tracks: u32,
    cover_path: &Path,
    format: &str,
) -> Result<()> {
    let mut tag = id3::Tag::read_from_path(file_path).unwrap_or_else(|_| id3::Tag::new());

    tag.set_title(&track.title);
    tag.set_album(&disc_info.title);

    let artist = if track.authers.is_empty() {
        &disc_info.label
    } else {
        &track.authers
    };
    tag.set_artist(artist);
    tag.set_album_artist(&disc_info.label);

    tag.set_track(track_num);
    tag.set_total_tracks(total_tracks);

    // Year (TYER compat) + full date as TDRC (ID3v2.4 recording time).
    if let Some(date_str) = disc_info.release_date.as_deref() {
        if let Some(year_str) = extract_year_from_date(date_str) {
            if let Ok(year) = year_str.parse::<i32>() {
                tag.set_year(year);
            }
        }
        if let Some(ts) = parse_release_date(date_str) {
            tag.set_date_recorded(ts);
        }
    }

    // All genre tags joined with null separator (ID3v2.4 multi-value text frame).
    if !disc_info.tags.is_empty() {
        tag.set_genre(disc_info.tags.join("\0"));
    }

    // Dizzylab disc ID and download format as custom TXXX frames.
    tag.add_frame(id3::frame::ExtendedText {
        description: "DIZZYLAB_ID".to_string(),
        value: disc_info.id.clone(),
    });
    tag.add_frame(id3::frame::ExtendedText {
        description: "BITRATE".to_string(),
        value: format.to_string(),
    });

    if cover_path.exists() {
        if let Ok(data) = std::fs::read(cover_path) {
            let mime_type = if cover_path.extension().and_then(|e| e.to_str()) == Some("png") {
                "image/png".to_string()
            } else {
                "image/jpeg".to_string()
            };
            // Remove any existing cover frames before adding.
            tag.remove_picture_by_type(id3::frame::PictureType::CoverFront);
            tag.add_frame(id3::frame::Picture {
                mime_type,
                picture_type: id3::frame::PictureType::CoverFront,
                description: String::new(),
                data,
            });
        }
    }

    tag.write_to_path(file_path, id3::Version::Id3v24)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_track(id: &str, title: &str) -> Track {
        Track {
            id: id.to_string(),
            discid: String::new(),
            title: title.to_string(),
            album: None,
            authers: String::new(),
            label: String::new(),
            url: String::new(),
            coverurl: String::new(),
            duration: None,
            local: None,
        }
    }

    #[test]
    fn natural_cmp_orders_unpadded_numbers_numerically() {
        let mut names = vec![
            "1 脉.flac",
            "10 指着时间.flac",
            "11 21.flac",
            "12 Human Vapor Deposition.flac",
            "2 窥见碗中砂。.flac",
            "9 Poland, 1944.flac",
        ];
        names.sort_by(|left, right| natural_cmp(left, right));
        assert_eq!(
            names,
            vec![
                "1 脉.flac",
                "2 窥见碗中砂。.flac",
                "9 Poland, 1944.flac",
                "10 指着时间.flac",
                "11 21.flac",
                "12 Human Vapor Deposition.flac",
            ]
        );
    }

    #[test]
    fn match_flac_files_handles_ten_plus_unpadded_tracks() {
        let titles = [
            "脉",
            "窥见碗中砂。",
            "饵",
            "野兽",
            "Windshifter",
            "再见，",
            "在暴雨凝滞前死去",
            "告别",
            "Poland, 1944",
            "指着时间",
            "21",
            "Human Vapor Deposition",
        ];
        let tracks: Vec<Track> = titles
            .iter()
            .enumerate()
            .map(|(idx, title)| make_track(&(idx + 1).to_string(), title))
            .collect();
        // Deliberately feed in ASCII lexicographical order (1, 10, 11, 12, 2..9).
        let mut files: Vec<PathBuf> = titles
            .iter()
            .enumerate()
            .map(|(idx, title)| PathBuf::from(format!("/album/{} {}.flac", idx + 1, title)))
            .collect();
        files.sort();

        let matched = match_flac_files_to_tracks(&files, &tracks);
        assert_eq!(matched.len(), 12);
        for (idx, (path, track, track_num)) in matched.iter().enumerate() {
            assert_eq!(*track_num, (idx + 1) as u32);
            assert_eq!(track.title, titles[idx]);
            assert_eq!(
                path.file_name().and_then(|name| name.to_str()),
                Some(format!("{} {}.flac", idx + 1, titles[idx]).as_str())
            );
        }
    }

    #[test]
    fn match_flac_files_preserves_alignment_when_track_missing_or_empty_title() {
        let tracks = vec![
            make_track("1", "First"),
            make_track("2", "Second"),
            make_track("3", ""),
            make_track("4", "Fourth"),
        ];
        // Track 2 is missing; track 3 has an empty title ("3 .flac").
        let files = vec![
            PathBuf::from("/album/4 Fourth.flac"),
            PathBuf::from("/album/1 First.flac"),
            PathBuf::from("/album/3 .flac"),
        ];

        let matched = match_flac_files_to_tracks(&files, &tracks);
        assert_eq!(matched.len(), 3);
        assert_eq!(matched[0].2, 1);
        assert_eq!(matched[0].1.title, "First");
        assert_eq!(matched[1].2, 3);
        assert_eq!(matched[1].1.title, "");
        assert_eq!(matched[2].2, 4);
        assert_eq!(matched[2].1.title, "Fourth");
    }

    #[test]
    fn match_flac_files_falls_back_to_title_and_natural_order_without_prefixes() {
        let tracks = vec![
            make_track("1", "Alpha"),
            make_track("2", "Beta"),
            make_track("3", "Gamma"),
        ];
        let files = vec![
            PathBuf::from("/album/Gamma.flac"),
            PathBuf::from("/album/Alpha.flac"),
            PathBuf::from("/album/UnrelatedName.flac"),
        ];

        let matched = match_flac_files_to_tracks(&files, &tracks);
        assert_eq!(matched.len(), 3);
        assert_eq!(matched[0].0, &PathBuf::from("/album/Alpha.flac"));
        assert_eq!(matched[0].2, 1);
        assert_eq!(matched[1].0, &PathBuf::from("/album/UnrelatedName.flac"));
        assert_eq!(matched[1].2, 2);
        assert_eq!(matched[2].0, &PathBuf::from("/album/Gamma.flac"));
        assert_eq!(matched[2].2, 3);
    }
}
