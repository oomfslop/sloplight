// WIC-based image conversion to PNG 96 DPI

#include "image_convert.h"

#include <algorithm>
#include <vector>

#include <wincodec.h>
#include <Windows.h>
#include <winrt/base.h>

namespace platf::img {

  struct CoInitGuard {
    bool inited = false;

    CoInitGuard() {
      inited = SUCCEEDED(CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE));
    }

    ~CoInitGuard() {
      if (inited) {
        CoUninitialize();
      }
    }
  };

  bool convert_to_png_96dpi(const std::wstring &src_path, const std::wstring &dst_path) {
    CoInitGuard co;
    winrt::com_ptr<IWICImagingFactory> factory;
    if (FAILED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(factory.put())))) {
      return false;
    }

    winrt::com_ptr<IWICBitmapDecoder> decoder;
    if (FAILED(factory->CreateDecoderFromFilename(src_path.c_str(), nullptr, GENERIC_READ, WICDecodeMetadataCacheOnDemand, decoder.put()))) {
      return false;
    }

    winrt::com_ptr<IWICBitmapFrameDecode> frame;
    if (FAILED(decoder->GetFrame(0, frame.put()))) {
      return false;
    }

    // Convert to a well-supported pixel format if needed
    GUID pf = GUID_WICPixelFormat32bppPBGRA;
    winrt::com_ptr<IWICFormatConverter> converter;
    if (FAILED(factory->CreateFormatConverter(converter.put()))) {
      return false;
    }
    if (FAILED(converter->Initialize(frame.get(), pf, WICBitmapDitherTypeNone, nullptr, 0.0, WICBitmapPaletteTypeCustom))) {
      return false;
    }

    // Create output stream and encoder
    winrt::com_ptr<IWICStream> stream;
    if (FAILED(factory->CreateStream(stream.put()))) {
      return false;
    }
    if (FAILED(stream->InitializeFromFilename(dst_path.c_str(), GENERIC_WRITE))) {
      return false;
    }

    winrt::com_ptr<IWICBitmapEncoder> encoder;
    if (FAILED(factory->CreateEncoder(GUID_ContainerFormatPng, nullptr, encoder.put()))) {
      return false;
    }
    if (FAILED(encoder->Initialize(stream.get(), WICBitmapEncoderNoCache))) {
      return false;
    }

    winrt::com_ptr<IWICBitmapFrameEncode> fenc;
    winrt::com_ptr<IPropertyBag2> props;
    if (FAILED(encoder->CreateNewFrame(fenc.put(), props.put()))) {
      return false;
    }
    if (FAILED(fenc->Initialize(props.get()))) {
      return false;
    }

    // Set 96 DPI to avoid scaling issues
    if (FAILED(fenc->SetResolution(96.0, 96.0))) {
      return false;
    }

    UINT w = 0, h = 0;
    if (FAILED(converter->GetSize(&w, &h))) {
      return false;
    }
    if (FAILED(fenc->SetSize(w, h))) {
      return false;
    }
    WICPixelFormatGUID outFmt = GUID_WICPixelFormat32bppPBGRA;
    if (FAILED(fenc->SetPixelFormat(&outFmt))) {
      return false;
    }

    // Write pixels with no resampling (preserve pixel dimensions)
    const UINT stride = w * 4;
    const UINT bufSize = stride * h;
    std::unique_ptr<BYTE[]> buffer = std::make_unique<BYTE[]>(bufSize);
    if (FAILED(converter->CopyPixels(nullptr, stride, bufSize, buffer.get()))) {
      return false;
    }
    if (FAILED(fenc->WritePixels(h, stride, bufSize, buffer.get()))) {
      return false;
    }
    if (FAILED(fenc->Commit())) {
      return false;
    }
    if (FAILED(encoder->Commit())) {
      return false;
    }
    return true;
  }

  namespace {
    // Wide resource-type ids (the RT_GROUP_ICON / RT_ICON macros resolve to the ANSI form
    // unless UNICODE is defined for this translation unit).
    const LPCWSTR kRtGroupIconW = MAKEINTRESOURCEW(14);
    const LPCWSTR kRtIconW = MAKEINTRESOURCEW(3);

    // Encode a WIC bitmap source to a 96 DPI PNG (straight alpha, 32bpp BGRA).
    bool encode_source_to_png(IWICImagingFactory *factory, IWICBitmapSource *src, const std::wstring &dst_path) {
      UINT w = 0, h = 0;
      if (FAILED(src->GetSize(&w, &h)) || w == 0 || h == 0) {
        return false;
      }
      winrt::com_ptr<IWICStream> stream;
      if (FAILED(factory->CreateStream(stream.put()))) {
        return false;
      }
      if (FAILED(stream->InitializeFromFilename(dst_path.c_str(), GENERIC_WRITE))) {
        return false;
      }
      winrt::com_ptr<IWICBitmapEncoder> encoder;
      if (FAILED(factory->CreateEncoder(GUID_ContainerFormatPng, nullptr, encoder.put()))) {
        return false;
      }
      if (FAILED(encoder->Initialize(stream.get(), WICBitmapEncoderNoCache))) {
        return false;
      }
      winrt::com_ptr<IWICBitmapFrameEncode> fenc;
      winrt::com_ptr<IPropertyBag2> props;
      if (FAILED(encoder->CreateNewFrame(fenc.put(), props.put()))) {
        return false;
      }
      if (FAILED(fenc->Initialize(props.get()))) {
        return false;
      }
      fenc->SetResolution(96.0, 96.0);
      if (FAILED(fenc->SetSize(w, h))) {
        return false;
      }
      WICPixelFormatGUID outFmt = GUID_WICPixelFormat32bppBGRA;
      if (FAILED(fenc->SetPixelFormat(&outFmt))) {
        return false;
      }
      if (FAILED(fenc->WriteSource(src, nullptr))) {
        return false;
      }
      if (FAILED(fenc->Commit())) {
        return false;
      }
      if (FAILED(encoder->Commit())) {
        return false;
      }
      return true;
    }

    bool encode_hicon_to_png(HICON hicon, const std::wstring &dst_path) {
      CoInitGuard co;
      winrt::com_ptr<IWICImagingFactory> factory;
      if (FAILED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(factory.put())))) {
        return false;
      }
      winrt::com_ptr<IWICBitmap> bmp;
      if (FAILED(factory->CreateBitmapFromHICON(hicon, bmp.put()))) {
        return false;
      }
      // Normalize to straight-alpha BGRA so the PNG keeps a clean transparent background.
      winrt::com_ptr<IWICFormatConverter> conv;
      if (FAILED(factory->CreateFormatConverter(conv.put()))) {
        return false;
      }
      if (FAILED(conv->Initialize(bmp.get(), GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, nullptr, 0.0, WICBitmapPaletteTypeCustom))) {
        return false;
      }
      return encode_source_to_png(factory.get(), conv.get(), dst_path);
    }

    // Walk the RT_GROUP_ICON directories, tracking the largest icon and its RT_ICON id.
    struct IconScan {
      int best_dim = 0;  ///< Largest icon dimension found (px). 0 == none.
      WORD best_id = 0;  ///< RT_ICON resource id for the largest icon.
    };

    void scan_icon_group(HMODULE mod, LPCWSTR name, IconScan &scan) {
      HRSRC res = FindResourceW(mod, name, kRtGroupIconW);
      if (!res) {
        return;
      }
      HGLOBAL glob = LoadResource(mod, res);
      if (!glob) {
        return;
      }
      const BYTE *data = static_cast<const BYTE *>(LockResource(glob));
      const DWORD size = SizeofResource(mod, res);
      if (!data || size < 6) {
        return;
      }
      // GRPICONDIR: WORD reserved, WORD type, WORD count, then count * GRPICONDIRENTRY (14 bytes).
      const WORD count = *reinterpret_cast<const WORD *>(data + 4);
      const size_t needed = 6 + static_cast<size_t>(count) * 14;
      if (size < needed) {
        return;
      }
      for (WORD i = 0; i < count; ++i) {
        const BYTE *entry = data + 6 + static_cast<size_t>(i) * 14;
        int width = entry[0];  // 0 encodes 256
        int height = entry[1];
        if (width == 0) {
          width = 256;
        }
        if (height == 0) {
          height = 256;
        }
        const int dim = std::max(width, height);
        const WORD id = *reinterpret_cast<const WORD *>(entry + 12);
        if (dim > scan.best_dim) {
          scan.best_dim = dim;
          scan.best_id = id;
        }
      }
    }

    BOOL CALLBACK enum_icon_group_cb(HMODULE mod, LPCWSTR /*type*/, LPWSTR name, LONG_PTR param) {
      scan_icon_group(mod, name, *reinterpret_cast<IconScan *>(param));
      return TRUE;
    }
  }  // namespace

  namespace {
    bool encode_bitmap_to_png_bytes(IWICImagingFactory *factory, IWICBitmapSource *bmp, std::string &out_png) {
      winrt::com_ptr<IWICFormatConverter> conv;
      if (FAILED(factory->CreateFormatConverter(conv.put()))) return false;
      if (FAILED(conv->Initialize(bmp, GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, nullptr, 0.0, WICBitmapPaletteTypeCustom))) return false;
      winrt::com_ptr<IStream> stream;
      if (FAILED(CreateStreamOnHGlobal(nullptr, TRUE, stream.put()))) return false;
      winrt::com_ptr<IWICBitmapEncoder> encoder;
      if (FAILED(factory->CreateEncoder(GUID_ContainerFormatPng, nullptr, encoder.put()))) return false;
      if (FAILED(encoder->Initialize(stream.get(), WICBitmapEncoderNoCache))) return false;
      winrt::com_ptr<IWICBitmapFrameEncode> frame;
      if (FAILED(encoder->CreateNewFrame(frame.put(), nullptr))) return false;
      if (FAILED(frame->Initialize(nullptr))) return false;
      UINT w = 0, h = 0;
      conv->GetSize(&w, &h);
      frame->SetSize(w, h);
      WICPixelFormatGUID fmt = GUID_WICPixelFormat32bppBGRA;
      frame->SetPixelFormat(&fmt);
      if (FAILED(frame->WriteSource(conv.get(), nullptr))) return false;
      if (FAILED(frame->Commit()) || FAILED(encoder->Commit())) return false;
      HGLOBAL global = nullptr;
      if (FAILED(GetHGlobalFromStream(stream.get(), &global)) || !global) return false;
      const SIZE_T size = GlobalSize(global);
      const void *data = GlobalLock(global);
      if (!data) return false;
      out_png.assign(static_cast<const char *>(data), size);
      GlobalUnlock(global);
      // The stream owns the HGLOBAL (fDeleteOnRelease) and frees it on release.
      return !out_png.empty();
    }
  }  // namespace

  bool encode_hicon_to_png_bytes(void *hicon_raw, std::string &out_png) {
    CoInitGuard co;
    winrt::com_ptr<IWICImagingFactory> factory;
    if (FAILED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(factory.put())))) return false;
    winrt::com_ptr<IWICBitmap> bmp;
    if (FAILED(factory->CreateBitmapFromHICON(static_cast<HICON>(hicon_raw), bmp.put()))) return false;
    return encode_bitmap_to_png_bytes(factory.get(), bmp.get(), out_png);
  }

  bool encode_hbitmap_to_png_bytes(void *hbitmap, std::string &out_png) {
    CoInitGuard co;
    winrt::com_ptr<IWICImagingFactory> factory;
    if (FAILED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(factory.put())))) return false;
    winrt::com_ptr<IWICBitmap> bmp;
    // Clipboard DIBs rarely carry meaningful alpha
    if (FAILED(factory->CreateBitmapFromHBITMAP(static_cast<HBITMAP>(hbitmap), nullptr, WICBitmapIgnoreAlpha, bmp.put()))) return false;
    return encode_bitmap_to_png_bytes(factory.get(), bmp.get(), out_png);
  }

  bool decode_image_to_dib(const std::string &image, std::string &out_dib) {
    CoInitGuard co;
    winrt::com_ptr<IWICImagingFactory> factory;
    if (FAILED(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(factory.put())))) return false;
    winrt::com_ptr<IWICStream> stream;
    if (FAILED(factory->CreateStream(stream.put()))) return false;
    if (FAILED(stream->InitializeFromMemory(reinterpret_cast<BYTE *>(const_cast<char *>(image.data())), static_cast<DWORD>(image.size())))) return false;
    winrt::com_ptr<IWICBitmapDecoder> decoder;
    if (FAILED(factory->CreateDecoderFromStream(stream.get(), nullptr, WICDecodeMetadataCacheOnDemand, decoder.put()))) return false;
    winrt::com_ptr<IWICBitmapFrameDecode> frame;
    if (FAILED(decoder->GetFrame(0, frame.put()))) return false;
    winrt::com_ptr<IWICFormatConverter> conv;
    if (FAILED(factory->CreateFormatConverter(conv.put()))) return false;
    if (FAILED(conv->Initialize(frame.get(), GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, nullptr, 0.0, WICBitmapPaletteTypeCustom))) return false;
    UINT w = 0, h = 0;
    if (FAILED(conv->GetSize(&w, &h)) || w == 0 || h == 0) return false;
    const UINT stride = w * 4;
    std::vector<BYTE> pixels(std::size_t(stride) * h);
    if (FAILED(conv->CopyPixels(nullptr, stride, static_cast<UINT>(pixels.size()), pixels.data()))) return false;
    BITMAPINFOHEADER header {};
    header.biSize = sizeof(header);
    header.biWidth = static_cast<LONG>(w);
    header.biHeight = static_cast<LONG>(h);
    header.biPlanes = 1;
    header.biBitCount = 32;
    header.biCompression = BI_RGB;
    header.biSizeImage = static_cast<DWORD>(pixels.size());
    out_dib.assign(reinterpret_cast<const char *>(&header), sizeof(header));
    out_dib.reserve(sizeof(header) + pixels.size());
    for (UINT y = h; y-- > 0;) {
      out_dib.append(reinterpret_cast<const char *>(pixels.data()) + std::size_t(y) * stride, stride);
    }
    return true;
  }

  bool extract_largest_icon_png(const std::wstring &exe_path, const std::wstring &dst_path, int &out_native_size) {
    out_native_size = 0;
    HMODULE mod = LoadLibraryExW(exe_path.c_str(), nullptr, LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE);
    if (!mod) {
      return false;
    }
    IconScan scan;
    EnumResourceNamesW(mod, kRtGroupIconW, enum_icon_group_cb, reinterpret_cast<LONG_PTR>(&scan));
    if (scan.best_dim == 0 || scan.best_id == 0) {
      FreeLibrary(mod);
      return false;
    }

    HRSRC res = FindResourceW(mod, MAKEINTRESOURCEW(scan.best_id), kRtIconW);
    HGLOBAL glob = res ? LoadResource(mod, res) : nullptr;
    const BYTE *bytes = glob ? static_cast<const BYTE *>(LockResource(glob)) : nullptr;
    const DWORD bytes_size = res ? SizeofResource(mod, res) : 0;
    HICON hicon = nullptr;
    if (bytes && bytes_size) {
      // 0x00030000 selects the standard icon resource version. Passing the selected
      // resource dimension avoids Windows shrinking the icon to the default 32px system size.
      hicon = CreateIconFromResourceEx(const_cast<PBYTE>(bytes), bytes_size, TRUE, 0x00030000, scan.best_dim, scan.best_dim, LR_DEFAULTCOLOR);
    }
    FreeLibrary(mod);  // HICON keeps its own copy of the bits.
    if (!hicon) {
      return false;
    }

    const bool ok = encode_hicon_to_png(hicon, dst_path);
    DestroyIcon(hicon);
    if (ok) {
      out_native_size = scan.best_dim;
    }
    return ok;
  }
}  // namespace platf::img
