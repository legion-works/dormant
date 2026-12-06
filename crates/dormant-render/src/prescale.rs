//! Screen-size copies of local screensaver images.

#[cfg(any(target_os = "linux", test))]
use std::borrow::Cow;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::metadata::Orientation;
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader,
};

#[cfg(any(target_os = "linux", test))]
use crate::playlist::{MediaKind, PlaylistItem};

const ENTRY_PREFIX: &str = "copy-v1-";
const SOURCE_FILE: &str = "source";
const IMAGE_FILE: &str = "image.png";

/// Cache location and panel mode for one screensaver playlist.
#[derive(Clone, Debug)]
pub struct ScreenCopies {
    root: PathBuf,
    target: (u32, u32),
}

impl ScreenCopies {
    /// Open the screensaver cache for a known output size without creating files.
    #[must_use]
    pub fn for_output(target: (u32, u32)) -> Option<Self> {
        Some(Self {
            root: cache_root()?,
            target,
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn covers(&self, (width, height): (u32, u32)) -> bool {
        self.target.0 >= width && self.target.1 >= height
    }

    #[cfg(test)]
    pub(crate) fn at(root: PathBuf, target: (u32, u32)) -> Self {
        Self { root, target }
    }

    pub(crate) fn lookup(&self, source: &Path) -> Option<PathBuf> {
        let source = source.canonicalize().ok()?;
        let stamp = SourceStamp::read(&source).ok()?;
        let entry = self.entry(&source, &stamp);
        let owner = fs::read_to_string(entry.join(SOURCE_FILE)).ok()?;
        let image = entry.join(IMAGE_FILE);
        (Path::new(&owner) == source && image.is_file()).then_some(image)
    }

    #[cfg(test)]
    fn prepare(&self, source: &Path, decoded: &DynamicImage) -> io::Result<()> {
        let source = source.canonicalize()?;
        let stamp = SourceStamp::read(&source)?;
        self.prepare_version(&source, &stamp, decoded)
    }

    pub(crate) fn prepare_cached_source(
        &self,
        source: &Path,
        stamp: &SourceStamp,
    ) -> io::Result<()> {
        if self.lookup(source).is_some() {
            return Ok(());
        }
        let reader = || ImageReader::open(source)?.with_guessed_format();
        let dimensions = reader()?.into_dimensions().map_err(io::Error::other)?;
        if cover_size(dimensions, self.target).is_some() {
            let decoded = reader()?.decode().map_err(io::Error::other)?;
            self.prepare_version(source, stamp, &decoded)?;
        }
        Ok(())
    }

    pub(crate) fn prepare_version(
        &self,
        source: &Path,
        stamp: &SourceStamp,
        decoded: &DynamicImage,
    ) -> io::Result<()> {
        let size = (decoded.width(), decoded.height());
        let Some((width, height)) = cover_size(size, self.target) else {
            return Ok(());
        };
        if self.lookup(source).is_some() {
            return Ok(());
        }
        let Some(source_text) = source.to_str() else {
            return Ok(());
        };
        let Some(still) = still_image(source).map_err(io::Error::other)? else {
            return Ok(());
        };
        let (pixel_type, color) = match decoded.color() {
            image::ColorType::L8 => (PixelType::U8, ExtendedColorType::L8),
            image::ColorType::La8 => (PixelType::U8x2, ExtendedColorType::La8),
            image::ColorType::Rgb8 => (PixelType::U8x3, ExtendedColorType::Rgb8),
            image::ColorType::Rgba8 => (PixelType::U8x4, ExtendedColorType::Rgba8),
            _ => return Ok(()),
        };
        // Borrow the decoded pixels so the resize does not need an RGB(A) conversion.
        let view = ImageRef::new(size.0, size.1, decoded.as_bytes(), pixel_type)
            .map_err(io::Error::other)?;
        let mut resized = Image::new(width, height, pixel_type);
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
        Resizer::new()
            .resize(&view, &mut resized, &options)
            .map_err(io::Error::other)?;

        let entry = self.entry(source, stamp);
        fs::create_dir_all(&entry)?;
        let mut owner = tempfile::NamedTempFile::new_in(&entry)?;
        owner.write_all(source_text.as_bytes())?;
        owner.persist(entry.join(SOURCE_FILE))?;

        let mut copy = tempfile::NamedTempFile::new_in(&entry)?;
        let mut writer = BufWriter::new(copy.as_file_mut());
        let mut encoder =
            PngEncoder::new_with_quality(&mut writer, CompressionType::Fast, PngFilter::Adaptive);
        if let Some(profile) = still.profile {
            encoder.set_icc_profile(profile).map_err(io::Error::other)?;
        }
        encoder
            .write_image(resized.buffer(), width, height, color)
            .map_err(io::Error::other)?;
        writer.flush()?;
        drop(writer);
        if SourceStamp::read(source)
            .as_ref()
            .is_ok_and(|current| current == stamp)
        {
            copy.persist(entry.join(IMAGE_FILE))?;
        }
        Ok(())
    }

    fn entry(&self, source: &Path, stamp: &SourceStamp) -> PathBuf {
        self.root.join(format!(
            "{}-{}x{}",
            stamp.key(source),
            self.target.0,
            self.target.1
        ))
    }

    #[cfg(test)]
    fn prune(&self) -> io::Result<()> {
        prune_at(&self.root)
    }
}

struct StillImage {
    profile: Option<Vec<u8>>,
}

fn still_image(source: &Path) -> image::ImageResult<Option<StillImage>> {
    let reader = ImageReader::open(source)?.with_guessed_format()?;
    let file = || fs::File::open(source).map(BufReader::new);
    let animated = match reader.format() {
        Some(ImageFormat::Gif) => true,
        Some(ImageFormat::Png) => image::codecs::png::PngDecoder::new(file()?)?.is_apng()?,
        Some(ImageFormat::WebP) => image::codecs::webp::WebPDecoder::new(file()?)?.has_animation(),
        _ => false,
    };
    if animated {
        return Ok(None);
    }
    let mut decoder = reader.into_decoder()?;
    if decoder.orientation()? != Orientation::NoTransforms {
        return Ok(None);
    }
    Ok(Some(StillImage {
        profile: decoder.icc_profile()?,
    }))
}

fn cache_root() -> Option<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|p| p.join(".cache")))?;
    Some(base.join("dormant/screensaver"))
}

#[derive(Debug, Eq, PartialEq, Hash)]
pub(crate) struct SourceStamp {
    modified: SystemTime,
    bytes: u64,
}

impl SourceStamp {
    pub(crate) fn read(source: &Path) -> io::Result<Self> {
        let metadata = fs::metadata(source)?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular image file",
            ));
        }
        Ok(Self {
            modified: metadata.modified()?,
            bytes: metadata.len(),
        })
    }

    fn key(&self, source: &Path) -> String {
        let mut digest = DefaultHasher::new();
        (source, self).hash(&mut digest);
        format!("{ENTRY_PREFIX}{:016x}", digest.finish())
    }
}

fn cover_size((w, h): (u32, u32), (tw, th): (u32, u32)) -> Option<(u32, u32)> {
    if tw == 0 || th == 0 || w <= tw || h <= th {
        return None;
    }
    let (w, h, tw, th) = (u64::from(w), u64::from(h), u64::from(tw), u64::from(th));
    let (width, height) = if w * th <= h * tw {
        (tw, (h * tw).div_ceil(w))
    } else {
        ((w * th).div_ceil(h), th)
    };
    Some((width.try_into().ok()?, height.try_into().ok()?))
}

/// Remove copies of deleted or changed source files. Unreadable sources stay in the cache.
///
/// # Errors
/// Returns an error if the cache directory cannot be read or an obsolete entry cannot be removed.
pub fn prune_screen_copies() -> io::Result<()> {
    cache_root().map_or(Ok(()), |root| prune_at(&root))
}

fn prune_at(root: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| name.starts_with(ENTRY_PREFIX)) else {
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let Ok(source) = fs::read_to_string(path.join(SOURCE_FILE)) else {
            continue;
        };
        let source = Path::new(&source);
        let obsolete = match SourceStamp::read(source) {
            Ok(stamp) => !name.starts_with(&format!("{}-", stamp.key(source))),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        };
        if obsolete {
            fs::remove_dir_all(&path)?;
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn playback_uri<'a>(item: &'a PlaylistItem, copies: &ScreenCopies) -> Cow<'a, str> {
    let source = Path::new(&item.uri);
    if item.media_kind == MediaKind::Image
        && source.is_absolute()
        && let Some(copy) = copies.lookup(source)
        && let Ok(uri) = copy.into_os_string().into_string()
    {
        Cow::Owned(uri)
    } else {
        Cow::Borrowed(&item.uri)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    fn fixture(dir: &Path) -> (ScreenCopies, PathBuf, DynamicImage, PlaylistItem) {
        let decoded = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            120,
            80,
            image::Rgb([32, 123, 211]),
        ));
        let source = dir.join("source.png");
        decoded.save(&source).unwrap();
        let item = PlaylistItem {
            uri: source.to_str().unwrap().to_owned(),
            ..PlaylistItem::default()
        };
        let copies = ScreenCopies::at(dir.join("cache"), (60, 40));
        (copies, source, decoded, item)
    }

    #[test]
    fn oversized_item_plays_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (copies, source, decoded, item) = fixture(dir.path());
        copies.prepare(&source, &decoded).unwrap();
        let uri = playback_uri(&item, &copies);
        assert_ne!(uri, item.uri, "mpv must receive the cache copy");
        let played = Path::new(uri.as_ref());
        assert!(played.starts_with(copies.root));
        assert_eq!(image::image_dimensions(played).unwrap(), (60, 40));
        assert_eq!(
            item.uri,
            source.to_str().unwrap(),
            "source identity changed"
        );
    }

    #[test]
    fn missing_and_stale_copy_play_original() {
        let dir = tempfile::tempdir().unwrap();
        let (copies, source, decoded, item) = fixture(dir.path());
        copies.prepare(&source, &decoded).unwrap();
        let uri = playback_uri(&item, &copies);
        assert_ne!(uri, item.uri, "fixture must have a live cache copy");
        fs::remove_file(uri.as_ref()).unwrap();
        assert_eq!(playback_uri(&item, &copies), item.uri, "missing copy");

        copies.prepare(&source, &decoded).unwrap();
        assert_ne!(playback_uri(&item, &copies), item.uri);
        OpenOptions::new()
            .append(true)
            .open(&source)
            .unwrap()
            .write_all(&[0])
            .unwrap();
        assert_eq!(playback_uri(&item, &copies), item.uri, "stale copy");
    }

    #[test]
    fn deleted_source_copy_is_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let (copies, source, _, _) = fixture(dir.path());
        let entry = copies.root.join("copy-v1-0123456789abcdef-60x40");
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("source"), source.to_str().unwrap()).unwrap();
        fs::write(entry.join("image.png"), b"cache fixture").unwrap();
        fs::remove_file(source).unwrap();

        copies.prune().unwrap();
        assert!(
            !entry.exists(),
            "copy with a deleted source must be removed"
        );
    }
}
