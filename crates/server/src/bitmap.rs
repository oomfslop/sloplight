//! Windows bitmaps as PNG and the other way around

use std::io::Cursor;
use std::slice;

use image::{ExtendedColorType, ImageEncoder, ImageFormat, codecs::png::PngEncoder};
use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER, HBITMAP, HPALETTE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICBitmap, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapIgnoreAlpha, WICBitmapPaletteTypeCustom,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoUninitialize,
};

/// A PNG of the bitmap `create` makes
pub fn encode_bitmap(
    create: impl FnOnce(&IWICImagingFactory) -> windows::core::Result<IWICBitmap>,
) -> Option<Vec<u8>> {
    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let flags = COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE;
    let _apartment = Apartment(unsafe { CoInitializeEx(None, flags) }.is_ok());
    let (mut width, mut height) = (0, 0);
    let pixels = unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let bitmap = create(&factory).ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &bitmap,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        converter.GetSize(&mut width, &mut height).ok()?;
        let mut pixels = vec![0; width as usize * height as usize * 4];
        converter
            .CopyPixels(std::ptr::null(), width * 4, &mut pixels)
            .ok()?;
        pixels
    };
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&pixels, width, height, ExtendedColorType::Rgba8)
        .ok()?;
    Some(png)
}

/// The contents of a CF_DIB: a header and BGRA rows from the bottom up
pub fn make_dib(png: &[u8]) -> Option<Vec<u8>> {
    let image = image::ImageReader::with_format(Cursor::new(png), ImageFormat::Png)
        .decode()
        .ok()?
        .into_rgba8();
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: image.width() as i32,
        biHeight: image.height() as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: image.len() as u32,
        ..Default::default()
    };
    let mut dib =
        unsafe { slice::from_raw_parts((&raw const header).cast::<u8>(), size_of_val(&header)) }
            .to_vec();
    dib.reserve(image.len());
    for row in image.rows().rev() {
        for pixel in row {
            let [red, green, blue, alpha] = pixel.0;
            dib.extend_from_slice(&[blue, green, red, alpha]);
        }
    }
    Some(dib)
}

/// A PNG without the alpha, which bitmaps on the clipboard rarely have a meaningful one in
pub fn encode_opaque(bitmap: HBITMAP) -> Option<Vec<u8>> {
    encode_bitmap(|factory| unsafe {
        factory.CreateBitmapFromHBITMAP(bitmap, HPALETTE::default(), WICBitmapIgnoreAlpha)
    })
}
