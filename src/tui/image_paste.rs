use anyhow::{Context, Result, ensure};
use arboard::{Clipboard, ImageData};
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

pub(super) async fn read() -> Result<Vec<u8>> {
    // An SSH process can only see the remote host's clipboard.
    ensure!(
        std::env::var_os("SSH_CONNECTION").is_none() && std::env::var_os("SSH_TTY").is_none(),
        "Image paste requires a local clipboard and is unavailable over SSH."
    );
    tokio::task::spawn_blocking(|| {
        let mut clipboard = Clipboard::new().context("Cannot open the system clipboard.")?;
        let image = clipboard.get_image().map_err(|error| match error {
            arboard::Error::ContentNotAvailable => anyhow::anyhow!("No image on the clipboard."),
            _ => anyhow::anyhow!("Cannot read clipboard image: {error}"),
        })?;
        encode(image).context("Cannot encode clipboard image as PNG.")
    })
    .await?
}

fn encode(image: ImageData<'_>) -> Result<Vec<u8>> {
    let mut png = Vec::new();
    PngEncoder::new(&mut png).write_image(
        &image.bytes,
        image.width.try_into()?,
        image.height.try_into()?,
        ExtendedColorType::Rgba8,
    )?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_pixels_round_trip_with_alpha() {
        let bytes = [255, 24, 0, 128, 80, 22, 74, 255];
        let png = encode(ImageData {
            width: 2,
            height: 1,
            bytes: bytes.as_slice().into(),
        })
        .unwrap();
        let decoded = image::load_from_memory(&png).unwrap().into_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.as_raw(), &bytes);
    }
}
