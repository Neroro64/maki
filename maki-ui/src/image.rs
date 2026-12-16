use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use image::{ImageBuffer, RgbaImage};
use maki_agent::{ImageMediaType, ImageSource};

pub(crate) const MAX_IMAGE_PIXELS: usize = 8_000_000;
pub(crate) const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const FILE_TOO_LARGE_MSG: &str = "Image file exceeds 20MB limit";

const IMAGE_EXTENSIONS: &[(&str, ImageMediaType)] = &[
    ("png", ImageMediaType::Png),
    ("jpg", ImageMediaType::Jpeg),
    ("jpeg", ImageMediaType::Jpeg),
    ("gif", ImageMediaType::Gif),
    ("webp", ImageMediaType::Webp),
];

pub fn media_type_for(path: &Path) -> Option<ImageMediaType> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    IMAGE_EXTENSIONS
        .iter()
        .find(|(e, _)| *e == ext)
        .map(|&(_, mt)| mt)
}

/// The images a paste attaches. A single line only has to parse as a path to
/// an image, and a path that fails to load falls back to its text. A
/// multi-line paste is a set of images only when every non-empty line is a
/// path to an existing image, so dragging several files in attaches them all
/// while a log or a snippet that mentions one stays text.
pub(crate) fn image_paths(text: &str) -> Option<Vec<(PathBuf, ImageMediaType)>> {
    let paths: Vec<_> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(try_parse_image_path)
        .collect::<Option<_>>()?;
    match paths.len() {
        0 => None,
        1 => Some(paths),
        _ if paths.iter().all(|(path, _)| path.is_file()) => Some(paths),
        _ => None,
    }
}

pub(crate) fn try_parse_image_path(text: &str) -> Option<(PathBuf, ImageMediaType)> {
    try_parse_image_path_with(text, Path::is_file)
}

fn try_parse_image_path_with(
    text: &str,
    probe: impl Fn(&Path) -> bool,
) -> Option<(PathBuf, ImageMediaType)> {
    let text = text.trim();
    let (path_str, was_file_uri) = match text.trim_matches('\'').strip_prefix("file://") {
        Some(rest) => (rest.replace("\\ ", " "), true),
        None => (unquote_shell_path_with(text, probe)?, false),
    };
    if path_str.contains("://") {
        return None;
    }
    let is_absolute =
        path_str.starts_with('/') || (cfg!(windows) && path_str.get(1..3) == Some(":\\"));
    if !was_file_uri && !is_absolute && !path_str.starts_with("~/") {
        return None;
    }
    let path = if let Some(rest) = path_str.strip_prefix("~/") {
        maki_storage::paths::home()?.join(rest)
    } else {
        PathBuf::from(&path_str)
    };
    let media_type = media_type_for(&path)?;
    Some((path, media_type))
}

fn unquote_shell_path_with(s: &str, probe: impl Fn(&Path) -> bool) -> Option<String> {
    #[cfg(windows)]
    {
        let native = s.trim_matches(['\'', '"']);
        if native.get(1..3) == Some(":\\") {
            return Some(native.replace("\\ ", " "));
        }
    }
    match shell_words::split(s).as_deref() {
        Ok([path]) => Some(path.clone()),
        // An unescaped space in a raw path is the one thing the split cannot
        // read, so it is the only case worth a disk probe. A sentence is no
        // path at all and must not touch the file system.
        _ if can_be_image_path(s) && probe(Path::new(s)) => Some(s.to_owned()),
        _ => None,
    }
}

/// A raw path gets a disk probe only when it could name an image: it ends in
/// an image extension and is absolute or `~/`, which is all
/// [`try_parse_image_path`] ever accepts.
fn can_be_image_path(s: &str) -> bool {
    let path = Path::new(s);
    media_type_for(path).is_some() && (path.is_absolute() || s.starts_with("~/"))
}

pub fn load_file_image(path: &Path, media_type: ImageMediaType) -> Result<ImageSource, String> {
    let read_err = |e: io::Error| format!("{}: {e}", path.display());
    let limit = MAX_IMAGE_BYTES as u64;
    let file = File::open(path).map_err(read_err)?;
    let len = file.metadata().map_err(read_err)?.len();
    if len > limit {
        return Err(FILE_TOO_LARGE_MSG.into());
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(read_err)?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(FILE_TOO_LARGE_MSG.into());
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(ImageSource::new(media_type, Arc::from(b64)))
}

pub(crate) fn load_clipboard_image() -> Result<ImageSource, String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    let img = cb.get_image().map_err(|e| e.to_string())?;
    let pixels = img
        .width
        .checked_mul(img.height)
        .ok_or_else(|| format!("Image dimensions overflow ({}x{})", img.width, img.height))?;
    if pixels > MAX_IMAGE_PIXELS {
        return Err(format!("Image too large ({}x{})", img.width, img.height));
    }
    let png_bytes = encode_rgba_to_png(img.width as u32, img.height as u32, &img.bytes)?;
    if png_bytes.len() > MAX_IMAGE_BYTES {
        return Err("Encoded image exceeds 20MB limit".into());
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    Ok(ImageSource::new(ImageMediaType::Png, Arc::from(b64)))
}

fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let img: RgbaImage =
        ImageBuffer::from_raw(width, height, rgba.to_vec()).ok_or("Invalid image dimensions")?;
    let mut buf = Vec::new();
    img.write_to(&mut io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;

    use super::*;
    use tempfile::TempDir;
    use test_case::test_case;

    const SMALL_IMAGE_BYTES: u64 = 13;
    const IMAGE_FILE_NAME: &str = "test.png";
    const SECOND_IMAGE_FILE_NAME: &str = "second.png";

    #[test_case("file:///home/user/photo.png",      "/home/user/photo.png",  ImageMediaType::Png  ; "file_uri_png")]
    #[test_case("file:///home/user/photo.jpg",      "/home/user/photo.jpg",  ImageMediaType::Jpeg ; "file_uri_jpg")]
    #[test_case("file:///home/user/photo.jpeg",     "/home/user/photo.jpeg", ImageMediaType::Jpeg ; "file_uri_jpeg")]
    #[test_case("file:///home/user/photo.gif",       "/home/user/photo.gif",  ImageMediaType::Gif  ; "file_uri_gif")]
    #[test_case("file:///home/user/photo.webp",      "/home/user/photo.webp", ImageMediaType::Webp ; "file_uri_webp")]
    #[test_case("/home/user/photo.png",              "/home/user/photo.png",  ImageMediaType::Png  ; "absolute_path")]
    #[test_case("  /home/user/photo.jpg\n",          "/home/user/photo.jpg",  ImageMediaType::Jpeg ; "trimmed_whitespace")]
    #[test_case("'/home/user/photo.png'",            "/home/user/photo.png",  ImageMediaType::Png  ; "single_quoted")]
    #[test_case("/home/user/my\\ photo.png",         "/home/user/my photo.png", ImageMediaType::Png ; "escaped_space")]
    #[test_case("/home/user/image\\ \\(14\\).png",   "/home/user/image (14).png", ImageMediaType::Png ; "escaped_parens")]
    #[test_case("/home/user/a\\&b\\'c.png",          "/home/user/a&b'c.png",  ImageMediaType::Png  ; "escaped_metachars")]
    #[test_case("'/home/user/it'\\''s (1).png'",     "/home/user/it's (1).png", ImageMediaType::Png ; "single_quoted_with_quote")]
    #[test_case("\"/home/user/image (14).png\"",     "/home/user/image (14).png", ImageMediaType::Png ; "double_quoted")]
    fn try_parse_image_path_valid(
        input: &str,
        expected_path: &str,
        expected_media: ImageMediaType,
    ) {
        let (path, media) = try_parse_image_path(input).expect("should parse");
        assert_eq!(path.to_str().unwrap(), expected_path);
        assert_eq!(media, expected_media);
    }

    #[test_case("my photo.png"   ; "raw_space")]
    #[test_case("image (14).png" ; "raw_parens")]
    #[test_case("it's.png"       ; "raw_quote")]
    fn try_parse_image_path_raw_existing_file(file_name: &str) {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join(file_name);
        fs::write(&file, b"").unwrap();
        let (path, media) = try_parse_image_path(file.to_str().unwrap()).expect("should parse");
        assert_eq!(path, file);
        assert_eq!(media, ImageMediaType::Png);
    }

    #[test]
    fn try_parse_image_path_tilde() {
        let (path, media) = try_parse_image_path("~/Pictures/photo.jpg").expect("should parse");
        let home = maki_storage::paths::home().unwrap();
        assert_eq!(path, home.join("Pictures/photo.jpg"));
        assert_eq!(media, ImageMediaType::Jpeg);
    }

    #[test_case("hello world"            ; "plain_text")]
    #[test_case("/home/user/readme.txt"  ; "non_image_ext")]
    #[test_case("/home/user/noext"       ; "no_extension")]
    #[test_case("https://example.com/a.png" ; "https_url")]
    #[test_case("relative.png"           ; "relative_path")]
    #[test_case("look at /home/user/photo.png" ; "embedded_path")]
    #[test_case("/home/user/a.png /home/user/b.png" ; "multiple_paths")]
    fn try_parse_image_path_none(input: &str) {
        assert!(try_parse_image_path(input).is_none());
    }

    #[test_case("a sentence with spaces and 'quotes'" ; "sentence")]
    #[test_case("see /home/user/photo.png and more"   ; "a_path_inside_prose")]
    fn a_paste_that_is_text_never_probes_the_disk(input: &str) {
        let probes = Cell::new(0);
        let probed = try_parse_image_path_with(input, |_| {
            probes.set(probes.get() + 1);
            true
        });
        assert!(probed.is_none());
        assert_eq!(probes.get(), 0, "text must not touch the file system");
    }

    #[test]
    fn image_paths_takes_every_existing_image_of_a_multi_line_paste() {
        let tmp = TempDir::new().unwrap();
        let first = tmp.path().join(IMAGE_FILE_NAME);
        let second = tmp.path().join(SECOND_IMAGE_FILE_NAME);
        fs::write(&first, b"").unwrap();
        fs::write(&second, b"").unwrap();
        let text = format!("{}\n\n{}\n", first.display(), second.display());
        let paths = image_paths(&text).expect("both lines name an existing image");
        assert_eq!(
            paths.iter().map(|(path, _)| path).collect::<Vec<_>>(),
            [&first, &second]
        );
    }

    #[test]
    fn image_paths_refuses_a_multi_line_paste_with_a_missing_image() {
        let tmp = TempDir::new().unwrap();
        let existing = tmp.path().join(IMAGE_FILE_NAME);
        let missing = tmp.path().join(SECOND_IMAGE_FILE_NAME);
        fs::write(&existing, b"").unwrap();
        let text = format!("{}\n{}", existing.display(), missing.display());
        assert!(image_paths(&text).is_none());
    }

    #[test]
    fn image_paths_keeps_a_multi_line_log_as_text() {
        let tmp = TempDir::new().unwrap();
        let image = tmp.path().join(IMAGE_FILE_NAME);
        fs::write(&image, b"").unwrap();
        let text = format!("build failed\n{}", image.display());
        assert!(image_paths(&text).is_none());
    }

    #[test]
    fn load_file_image_nonexistent() {
        let err = load_file_image(Path::new("/nonexistent/image.png"), ImageMediaType::Png);
        assert!(err.is_err());
    }

    #[test_case(SMALL_IMAGE_BYTES          => Ok(ImageMediaType::Png)       ; "small_file_loads")]
    #[test_case(MAX_IMAGE_BYTES as u64 + 1 => Err(FILE_TOO_LARGE_MSG.into()) ; "over_limit_rejected")]
    fn load_file_image_checks_size(len: u64) -> Result<ImageMediaType, String> {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(IMAGE_FILE_NAME);
        File::create(&path).unwrap().set_len(len).unwrap();
        load_file_image(&path, ImageMediaType::Png).map(|source| source.media_type)
    }
}
