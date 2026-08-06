//! Small formatting helpers shared across the app.

/// Which unit system sizes & speeds are shown in.
///
/// - [`Units::Binary`] uses 1024-based units: KiB, MiB, GiB (the default).
/// - [`Units::Decimal`] uses 1000-based units: KB, MB, GB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Units {
    /// 1024-based units (KiB, MiB, GiB).
    Binary,
    /// 1000-based units (KB, MB, GB).
    Decimal,
}

impl Units {
    /// Parse a config value (`"binary"` / `"decimal"`, case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "binary" | "bin" => Some(Self::Binary),
            "decimal" | "dec" | "si" => Some(Self::Decimal),
            _ => None,
        }
    }

    /// The canonical config value for this unit system.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Decimal => "decimal",
        }
    }

    /// Switch between the two unit systems (used by the `u` TUI key).
    pub fn toggle(self) -> Self {
        match self {
            Self::Binary => Self::Decimal,
            Self::Decimal => Self::Binary,
        }
    }
}

impl std::fmt::Display for Units {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Format a byte count as a human-readable string, e.g. `12.4 MiB` (binary)
/// or `12.4 MB` (decimal).
pub fn human_bytes(bytes: u64, units: Units) -> String {
    const BIN: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    const DEC: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (names, base) = match units {
        Units::Binary => (BIN, 1024.0),
        Units::Decimal => (DEC, 1000.0),
    };
    if bytes == 0 {
        return format!("0 {}", names[0]);
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= base && unit < names.len() - 1 {
        value /= base;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", names[0])
    } else {
        format!("{value:.1} {}", names[unit])
    }
}

/// Format a speed in bytes per second, e.g. `4.2 MiB/s` or `4.4 MB/s`.
pub fn human_speed(bytes_per_sec: f64, units: Units) -> String {
    if bytes_per_sec <= 0.0 {
        "0 B/s".into()
    } else {
        format!("{}/s", human_bytes(bytes_per_sec as u64, units))
    }
}

/// Format a number of seconds as a compact duration.
pub fn human_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// A deterministic 64-bit FNV-1a hash, used for stable staging directory names.
pub fn fnv1a(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in input.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Sanitize a filename so it is safe to use on disk.
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric()
                || matches!(c, '.' | '-' | '_' | ' ' | '(' | ')' | '[' | ']' | '+' | ',')
            {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.').to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "download".into()
    } else {
        trimmed
    }
}

/// Percent-decode the last path segment of a URL to use as a filename.
pub fn filename_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let seg = parsed.path_segments()?.next_back()?.to_string();
    if seg.is_empty() || seg == "/" {
        return None;
    }
    Some(
        percent_encoding::percent_decode_str(&seg)
            .decode_utf8_lossy()
            .into_owned(),
    )
}

/// Parse a total size out of a `Content-Range: bytes 0-0/12345` header.
pub fn parse_content_range_total(value: &str) -> Option<u64> {
    let after_slash = value.rsplit('/').next()?;
    if after_slash == "*" {
        return None;
    }
    after_slash.trim().parse().ok()
}

/// Parse a filename out of a `Content-Disposition` header
/// (handles both `filename="..."` and `filename*=UTF-8''...`).
pub fn parse_content_disposition(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    if let Some(idx) = lower.find("filename*=utf-8''") {
        let rest = &value[idx + "filename*=utf-8''".len()..];
        let end = rest.find(';').unwrap_or(rest.len());
        let raw = rest[..end].trim().trim_matches('"');
        if !raw.is_empty() {
            return Some(
                percent_encoding::percent_decode_str(raw)
                    .decode_utf8_lossy()
                    .into_owned(),
            );
        }
    }
    if let Some(idx) = lower.find("filename=") {
        let rest = &value[idx + "filename=".len()..];
        let end = rest.find(';').unwrap_or(rest.len());
        let raw = rest[..end].trim().trim_matches('"');
        if !raw.is_empty() {
            return Some(raw.to_string());
        }
    }
    None
}

/// Returns `true` if the URL points to a `.torrent` file (by path extension,
/// ignoring query parameters).
pub fn is_torrent_url(url: &str) -> bool {
    url.split('?').next().unwrap_or(url).ends_with(".torrent")
}

/// A coarse grouping of a downloaded file by its type, inferred from the file
/// extension. Used as a column in the TUI table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    Video,
    Audio,
    Image,
    Docs,
    Archive,
    App,
    Other,
}

impl Category {
    /// Human-readable label for the table column.
    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Image => "Image",
            Self::Docs => "Docs",
            Self::Archive => "Archive",
            Self::App => "App",
            Self::Other => "Other",
        }
    }
}

/// Infer a file's [`Category`] from its filename or URL (by lower-cased
/// extension). Names without a recognizable extension (or folder-like torrent
/// names) fall back to [`Category::Other`].
pub fn category_from_name(name: &str) -> Category {
    let base = name.split('?').next().unwrap_or(name);
    let ext = match base.rfind('.') {
        Some(i) => base[i + 1..].to_ascii_lowercase(),
        None => return Category::Other,
    };
    let ext = ext.trim();
    match ext {
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "flv" | "wmv" | "mpg" | "mpeg" | "m4v" | "ts"
        | "m2ts" => Category::Video,
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "opus" | "m4a" | "wma" | "mid" | "midi" => {
            Category::Audio
        }
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff"
        | "heic" => Category::Image,
        "pdf" | "txt" | "md" | "doc" | "docx" | "odt" | "rtf" | "xls" | "xlsx" | "csv" | "ppt"
        | "pptx" | "epub" | "mobi" | "tex" => Category::Docs,
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "tbz2" | "zst" | "lz"
        | "iso" | "cab" => Category::Archive,
        "exe" | "msi" | "apk" | "dmg" | "bin" | "appimage" | "deb" | "rpm" | "jar" | "sh"
        | "bat" | "ps1" => Category::App,
        _ => Category::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_parse_and_roundtrip() {
        assert_eq!(Units::parse("binary"), Some(Units::Binary));
        assert_eq!(Units::parse("DECIMAL"), Some(Units::Decimal));
        assert_eq!(Units::parse("dec"), Some(Units::Decimal));
        assert_eq!(Units::parse("kib"), None);
        assert_eq!(Units::Binary.as_str(), "binary");
        assert_eq!(Units::Binary.toggle(), Units::Decimal);
        assert_eq!(Units::Decimal.toggle(), Units::Binary);
    }

    #[test]
    fn human_bytes_binary_units() {
        assert_eq!(human_bytes(0, Units::Binary), "0 B");
        assert_eq!(human_bytes(512, Units::Binary), "512 B");
        assert_eq!(human_bytes(1024, Units::Binary), "1.0 KiB");
        assert_eq!(human_bytes(5 * 1024 * 1024, Units::Binary), "5.0 MiB");
        assert_eq!(
            human_bytes(3 * 1024 * 1024 * 1024, Units::Binary),
            "3.0 GiB"
        );
    }

    #[test]
    fn human_bytes_decimal_units() {
        assert_eq!(human_bytes(0, Units::Decimal), "0 B");
        assert_eq!(human_bytes(512, Units::Decimal), "512 B");
        assert_eq!(human_bytes(1000, Units::Decimal), "1.0 KB");
        assert_eq!(human_bytes(5_000_000, Units::Decimal), "5.0 MB");
        assert_eq!(human_bytes(3_000_000_000, Units::Decimal), "3.0 GB");
    }

    #[test]
    fn human_speed_units() {
        assert_eq!(human_speed(0.0, Units::Binary), "0 B/s");
        assert_eq!(
            human_speed(4.5 * 1024.0 * 1024.0, Units::Binary),
            "4.5 MiB/s"
        );
        assert_eq!(
            human_speed(4.5 * 1000.0 * 1000.0, Units::Decimal),
            "4.5 MB/s"
        );
    }

    #[test]
    fn category_from_name_infers_known_extensions() {
        assert_eq!(category_from_name("movie.mkv"), Category::Video);
        assert_eq!(category_from_name("song.MP3"), Category::Audio);
        assert_eq!(category_from_name("photo.jpeg"), Category::Image);
        assert_eq!(category_from_name("paper.pdf"), Category::Docs);
        assert_eq!(category_from_name("bundle.tar.gz"), Category::Archive);
        assert_eq!(category_from_name("setup.exe"), Category::App);
    }

    #[test]
    fn category_from_name_falls_back_and_strips_query() {
        assert_eq!(category_from_name("noext"), Category::Other);
        assert_eq!(
            category_from_name("archive.tar.gz?download=1"),
            Category::Archive
        );
        assert_eq!(category_from_name(""), Category::Other);
        assert_eq!(category_from_name(".hidden"), Category::Other);
    }
}
