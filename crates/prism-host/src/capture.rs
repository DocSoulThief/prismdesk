use anyhow::Result;

/// A captured desktop frame in tightly-packed BGRA8 format (4 bytes per pixel).
#[allow(dead_code)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Captures frames from Windows DXGI Desktop Duplication (preferred),
/// automatically falling back to high-speed reusable GDI DIBSection `BitBlt`
/// on hybrid-GPU / HDR / virtual-display configurations where DXGI returns UNSUPPORTED,
/// or synthetic 4:4:4 test pattern when `--test-pattern` is enabled.
pub enum ScreenCapturer {
    #[cfg(windows)]
    Dxgi(dxgi_impl::DxgiCapturer),
    #[cfg(windows)]
    Gdi(gdi_impl::GdiCapturer),
    #[cfg(target_os = "macos")]
    MacCg(mac_impl::MacCgCapturer),
    TestPattern(TestPatternCapturer),
}

impl ScreenCapturer {
    pub fn new(monitor_index: u32, test_pattern: bool) -> Result<Self> {
        if test_pattern {
            return Ok(Self::TestPattern(TestPatternCapturer::new(1920, 1080)));
        }
        #[cfg(windows)]
        {
            match dxgi_impl::DxgiCapturer::new(monitor_index) {
                Ok(c) => Ok(Self::Dxgi(c)),
                Err(dxgi_err) => {
                    tracing::warn!(
                        error = %format!("{dxgi_err:#}"),
                        monitor_index,
                        "DXGI Desktop Duplication unavailable on this GPU/output; switching seamlessly to high-speed GDI BitBlt capture"
                    );
                    Ok(Self::Gdi(gdi_impl::GdiCapturer::new(monitor_index)?))
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            match mac_impl::MacCgCapturer::new(monitor_index) {
                Ok(c) => Ok(Self::MacCg(c)),
                Err(e) => {
                    tracing::warn!(error = %e, "macOS CoreGraphics capture unavailable (grant Screen Recording permission in System Settings); falling back to test pattern");
                    Ok(Self::TestPattern(TestPatternCapturer::new(1920, 1080)))
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = monitor_index;
            tracing::warn!("Screen capture not yet implemented on this OS; using 4:4:4 test pattern");
            Ok(Self::TestPattern(TestPatternCapturer::new(1920, 1080)))
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            #[cfg(windows)]
            Self::Dxgi(c) => (c.width, c.height),
            #[cfg(windows)]
            Self::Gdi(c) => (c.width, c.height),
            #[cfg(target_os = "macos")]
            Self::MacCg(c) => (c.width, c.height),
            Self::TestPattern(c) => (c.width, c.height),
        }
    }

    /// Capture next frame into a caller-reused BGRA buffer (eliminates 885 MB/s per-frame heap zero-fill!).
    /// Returns `Ok(None)` when no desktop update occurred within `timeout_ms`.
    pub fn capture_into(
        &mut self,
        timeout_ms: u32,
        out_bgra: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32)>> {
        match self {
            #[cfg(windows)]
            Self::Dxgi(c) => c.capture_into(timeout_ms, out_bgra),
            #[cfg(windows)]
            Self::Gdi(c) => Ok(Some(c.capture_into(out_bgra)?)),
            #[cfg(target_os = "macos")]
            Self::MacCg(c) => Ok(Some(c.capture_into(out_bgra)?)),
            Self::TestPattern(c) => Ok(Some(c.next_frame_into(out_bgra))),
        }
    }

    /// Capture next frame. Returns `Ok(None)` when no desktop update occurred within `timeout_ms`.
    #[allow(dead_code)]
    pub fn capture(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        let mut bgra = Vec::new();
        match self.capture_into(timeout_ms, &mut bgra)? {
            Some((width, height)) => Ok(Some(CapturedFrame {
                width,
                height,
                bgra,
            })),
            None => Ok(None),
        }
    }
}

/// Generates a moving 4:4:4 chroma sharpness test pattern with 1-pixel red-on-blue & green-on-magenta
/// checkerboards and stripes that immediately reveal 4:2:0 blurring vs 4:4:4 sharpness.
pub struct TestPatternCapturer {
    pub width: u32,
    pub height: u32,
    tick: u32,
}

impl TestPatternCapturer {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            tick: 0,
        }
    }

    pub fn next_frame_into(&mut self, bgra: &mut Vec<u8>) -> (u32, u32) {
        let w = self.width as usize;
        let h = self.height as usize;
        bgra.resize(w * h * 4, 0);
        let shift = (self.tick * 4) as usize;
        self.tick = self.tick.wrapping_add(1);

        for y in 0..h {
            let row = &mut bgra[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let (r, g, b) = if y < h / 3 {
                    let bar = ((x + shift) % w) < 24;
                    if bar {
                        (255, 255, 255)
                    } else {
                        (((x * 255) / w) as u8, ((y * 255) / (h / 3)) as u8, 180)
                    }
                } else if y < (2 * h) / 3 {
                    if x < w / 2 {
                        if (x & 1) == 0 { (255, 0, 0) } else { (0, 0, 255) }
                    } else if ((x + y) & 1) == 0 {
                        (255, 0, 0)
                    } else {
                        (0, 255, 0)
                    }
                } else {
                    let bx = (x + shift) % 160;
                    if bx < 40 && (y % 40) < 20 {
                        (255, 40, 40)
                    } else if bx >= 60 && bx < 100 && (y % 40) < 20 {
                        (40, 255, 255)
                    } else {
                        (24, 26, 32)
                    }
                };
                let off = x * 4;
                row[off] = b;
                row[off + 1] = g;
                row[off + 2] = r;
                row[off + 3] = 255;
            }
        }

        (self.width, self.height)
    }
}

#[cfg(windows)]
mod dxgi_impl {
    use anyhow::{anyhow, Context, Result};
    use tracing::{info, warn};
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    };

    pub struct DxgiCapturer {
        monitor_index: u32,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        duplication: IDXGIOutputDuplication,
        staging: Option<ID3D11Texture2D>,
        pub width: u32,
        pub height: u32,
    }

    impl DxgiCapturer {
        pub fn new(monitor_index: u32) -> Result<Self> {
            let (device, context, duplication, width, height) = Self::init_dxgi(monitor_index)?;
            info!(monitor_index, width, height, "DXGI Desktop Duplication initialized");
            Ok(Self {
                monitor_index,
                device,
                context,
                duplication,
                staging: None,
                width,
                height,
            })
        }

        fn init_dxgi(
            monitor_index: u32,
        ) -> Result<(
            ID3D11Device,
            ID3D11DeviceContext,
            IDXGIOutputDuplication,
            u32,
            u32,
        )> {
            unsafe {
                let factory: IDXGIFactory1 =
                    CreateDXGIFactory1().context("CreateDXGIFactory1")?;

                let mut current_output_idx = 0u32;
                let mut adapter_idx = 0u32;
                let mut chosen: Option<(IDXGIAdapter1, IDXGIOutput1, u32, u32)> = None;

                while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                    let mut out_idx = 0u32;
                    while let Ok(output) = adapter.EnumOutputs(out_idx) {
                        let desc = output.GetDesc()?;
                        let rect = desc.DesktopCoordinates;
                        let w = (rect.right - rect.left).unsigned_abs();
                        let h = (rect.bottom - rect.top).unsigned_abs();
                        if current_output_idx == monitor_index {
                            let output1: IDXGIOutput1 = output.cast()?;
                            chosen = Some((adapter.clone(), output1, w, h));
                            break;
                        }
                        current_output_idx += 1;
                        out_idx += 1;
                    }
                    if chosen.is_some() {
                        break;
                    }
                    adapter_idx += 1;
                }

                let (adapter, output1, width, height) = chosen.ok_or_else(|| {
                    anyhow!("Monitor index {monitor_index} not found (total outputs: {current_output_idx})")
                })?;

                let mut device = None;
                let mut context = None;
                let feature_levels = [D3D_FEATURE_LEVEL_11_0];
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .context("D3D11CreateDevice on desktop adapter")?;

                let device = device.ok_or_else(|| anyhow!("D3D11 device missing"))?;
                let context = context.ok_or_else(|| anyhow!("D3D11 context missing"))?;
                let duplication = output1
                    .DuplicateOutput(&device)
                    .context("IDXGIOutput1::DuplicateOutput")?;

                Ok((device, context, duplication, width, height))
            }
        }

        fn ensure_staging(&mut self, desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
            if let Some(ref st) = self.staging {
                let mut cur = D3D11_TEXTURE2D_DESC::default();
                unsafe { st.GetDesc(&mut cur) };
                if cur.Width == desc.Width && cur.Height == desc.Height {
                    return Ok(st.clone());
                }
            }

            let mut staging_desc = *desc;
            staging_desc.Usage = D3D11_USAGE_STAGING;
            staging_desc.BindFlags = 0;
            staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            staging_desc.MiscFlags = 0;
            staging_desc.MipLevels = 1;
            staging_desc.ArraySize = 1;
            staging_desc.SampleDesc.Count = 1;
            staging_desc.SampleDesc.Quality = 0;
            staging_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;

            let mut tex = None;
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut tex))
                    .context("CreateTexture2D staging")?;
            }
            let tex = tex.ok_or_else(|| anyhow!("staging texture null"))?;
            self.width = desc.Width;
            self.height = desc.Height;
            self.staging = Some(tex.clone());
            Ok(tex)
        }

        pub fn capture_into(
            &mut self,
            timeout_ms: u32,
            bgra: &mut Vec<u8>,
        ) -> Result<Option<(u32, u32)>> {
            unsafe {
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource = None;
                let hr = self
                    .duplication
                    .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource);

                if let Err(e) = hr {
                    if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                        return Ok(None);
                    }
                    if e.code() == DXGI_ERROR_ACCESS_LOST {
                        warn!("DXGI Desktop Duplication access lost, reinitializing...");
                        let (dev, ctx, dup, w, h) = Self::init_dxgi(self.monitor_index)?;
                        self.device = dev;
                        self.context = ctx;
                        self.duplication = dup;
                        self.staging = None;
                        self.width = w;
                        self.height = h;
                        return Ok(None);
                    }
                    return Err(e.into());
                }

                let res = match resource {
                    Some(r) => r,
                    None => {
                        let _ = self.duplication.ReleaseFrame();
                        return Ok(None);
                    }
                };

                let result = (|| -> Result<(u32, u32)> {
                    let desktop_tex: ID3D11Texture2D = res.cast()?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    desktop_tex.GetDesc(&mut desc);

                    let staging = self.ensure_staging(&desc)?;
                    self.context.CopyResource(&staging, &desktop_tex);

                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .context("D3D11 Map staging texture")?;

                    let w = desc.Width as usize;
                    let h = desc.Height as usize;
                    let row_bytes = w * 4;
                    let pitch = mapped.RowPitch as usize;
                    let total = row_bytes * h;
                    if bgra.len() != total {
                        bgra.resize(total, 0);
                    }
                    let src_base = mapped.pData as *const u8;

                    if pitch == row_bytes {
                        std::ptr::copy_nonoverlapping(src_base, bgra.as_mut_ptr(), total);
                    } else {
                        for y in 0..h {
                            std::ptr::copy_nonoverlapping(
                                src_base.add(y * pitch),
                                bgra.as_mut_ptr().add(y * row_bytes),
                                row_bytes,
                            );
                        }
                    }

                    self.context.Unmap(&staging, 0);
                    Ok((desc.Width, desc.Height))
                })();

                let _ = self.duplication.ReleaseFrame();
                result.map(Some)
            }
        }
    }
}

#[cfg(windows)]
mod gdi_impl {
    use anyhow::{anyhow, Result};
    use std::ffi::c_void;
    use tracing::info;
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayDevicesW,
        EnumDisplaySettingsW, GetDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, CAPTUREBLT, DEVMODEW, DIB_RGB_COLORS, DISPLAY_DEVICEW, DISPLAY_DEVICE_ACTIVE,
        ENUM_CURRENT_SETTINGS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
    };

    /// High-speed reusable GDI DIBSection desktop capturer.
    /// Works reliably on hybrid-GPU laptops (Optimus/MSHybrid), HDR displays, and virtual adapters!
    pub struct GdiCapturer {
        origin_x: i32,
        origin_y: i32,
        pub width: u32,
        pub height: u32,
        mem_dc: HDC,
        dib: HBITMAP,
        old_obj: HGDIOBJ,
        bits_ptr: *const u8,
    }

    unsafe impl Send for GdiCapturer {}

    impl GdiCapturer {
        pub fn new(monitor_index: u32) -> Result<Self> {
            let (origin_x, origin_y, width, height) = find_monitor_rect(monitor_index);
            unsafe {
                let screen_dc = GetDC(None);
                if screen_dc.is_invalid() {
                    return Err(anyhow!("GetDC(NULL) failed"));
                }
                let mem_dc = CreateCompatibleDC(screen_dc);
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width as i32,
                        // Negative height = top-down BGRA DIB matching DXGI layout!
                        biHeight: -(height as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits: *mut c_void = std::ptr::null_mut();
                let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
                let _ = ReleaseDC(None, screen_dc);

                if dib.is_invalid() || bits.is_null() {
                    let _ = DeleteDC(mem_dc);
                    return Err(anyhow!("CreateDIBSection failed"));
                }
                let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));

                info!(
                    monitor_index,
                    origin_x,
                    origin_y,
                    width,
                    height,
                    "High-speed GDI DIBSection desktop capture initialized"
                );
                Ok(Self {
                    origin_x,
                    origin_y,
                    width,
                    height,
                    mem_dc,
                    dib,
                    old_obj,
                    bits_ptr: bits as *const u8,
                })
            }
        }

        pub fn capture_into(&mut self, bgra: &mut Vec<u8>) -> Result<(u32, u32)> {
            unsafe {
                let screen_dc = GetDC(None);
                if screen_dc.is_invalid() {
                    return Err(anyhow!("GetDC failed"));
                }
                let res = BitBlt(
                    self.mem_dc,
                    0,
                    0,
                    self.width as i32,
                    self.height as i32,
                    screen_dc,
                    self.origin_x,
                    self.origin_y,
                    SRCCOPY | CAPTUREBLT,
                );
                let _ = ReleaseDC(None, screen_dc);
                res?;

                let total = (self.width as usize) * (self.height as usize) * 4;
                if bgra.len() != total {
                    bgra.resize(total, 0);
                }
                std::ptr::copy_nonoverlapping(self.bits_ptr, bgra.as_mut_ptr(), total);
                Ok((self.width, self.height))
            }
        }
    }

    impl Drop for GdiCapturer {
        fn drop(&mut self) {
            unsafe {
                let _ = SelectObject(self.mem_dc, self.old_obj);
                let _ = DeleteObject(HGDIOBJ(self.dib.0));
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }

    fn find_monitor_rect(monitor_index: u32) -> (i32, i32, u32, u32) {
        let mut dev_idx = 0u32;
        let mut active_idx = 0u32;
        unsafe {
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), dev_idx, &mut dd, 0).as_bool() {
                    break;
                }
                dev_idx += 1;
                if (dd.StateFlags & DISPLAY_DEVICE_ACTIVE) == 0 {
                    continue;
                }
                let mut dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                if EnumDisplaySettingsW(
                    PCWSTR(dd.DeviceName.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut dm,
                )
                .as_bool()
                {
                    if active_idx == monitor_index {
                        let pos = dm.Anonymous1.Anonymous2.dmPosition;
                        return (pos.x, pos.y, dm.dmPelsWidth, dm.dmPelsHeight);
                    }
                    active_idx += 1;
                }
            }
            let w = GetSystemMetrics(SM_CXSCREEN).max(640) as u32;
            let h = GetSystemMetrics(SM_CYSCREEN).max(480) as u32;
            (0, 0, w, h)
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_impl {
    use anyhow::{anyhow, Result};
    use std::ffi::c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayCreateImage(display: u32) -> *mut c_void;
        fn CGImageGetWidth(image: *mut c_void) -> usize;
        fn CGImageGetHeight(image: *mut c_void) -> usize;
        fn CGImageGetBytesPerRow(image: *mut c_void) -> usize;
        fn CGImageGetDataProvider(image: *mut c_void) -> *mut c_void;
        fn CGDataProviderCopyData(provider: *mut c_void) -> *mut c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFDataGetBytePtr(the_data: *mut c_void) -> *const u8;
        fn CFDataGetLength(the_data: *mut c_void) -> isize;
        fn CFRelease(cf: *mut c_void);
    }

    pub struct MacCgCapturer {
        display_id: u32,
        pub width: u32,
        pub height: u32,
    }

    impl MacCgCapturer {
        pub fn new(_monitor_index: u32) -> Result<Self> {
            let display_id = unsafe { CGMainDisplayID() };
            let img = unsafe { CGDisplayCreateImage(display_id) };
            if img.is_null() {
                return Err(anyhow!(
                    "CGDisplayCreateImage returned null (please grant Screen Recording permission to PrismDesk)"
                ));
            }
            let width = unsafe { CGImageGetWidth(img) } as u32;
            let height = unsafe { CGImageGetHeight(img) } as u32;
            unsafe { CFRelease(img) };
            if width == 0 || height == 0 {
                return Err(anyhow!("macOS display returned 0x0 image"));
            }
            tracing::info!(display_id, width, height, "Initialized macOS CoreGraphics screen capturer");
            Ok(Self {
                display_id,
                width,
                height,
            })
        }

        pub fn capture_into(&mut self, out_bgra: &mut Vec<u8>) -> Result<(u32, u32)> {
            unsafe {
                let img = CGDisplayCreateImage(self.display_id);
                if img.is_null() {
                    return Err(anyhow!("CGDisplayCreateImage failed"));
                }
                let w = CGImageGetWidth(img);
                let h = CGImageGetHeight(img);
                let bpr = CGImageGetBytesPerRow(img);
                let provider = CGImageGetDataProvider(img);
                let cf_data = CGDataProviderCopyData(provider);
                if cf_data.is_null() {
                    CFRelease(img);
                    return Err(anyhow!("CGDataProviderCopyData returned null"));
                }
                let src_ptr = CFDataGetBytePtr(cf_data);
                let src_len = CFDataGetLength(cf_data).max(0) as usize;
                let row_bytes = w * 4;
                let total = row_bytes * h;
                out_bgra.resize(total, 0);

                if !src_ptr.is_null() && src_len >= h * bpr {
                    let src = std::slice::from_raw_parts(src_ptr, src_len);
                    if bpr == row_bytes {
                        out_bgra.copy_from_slice(&src[..total]);
                    } else {
                        for y in 0..h {
                            let s0 = y * bpr;
                            let d0 = y * row_bytes;
                            out_bgra[d0..d0 + row_bytes].copy_from_slice(&src[s0..s0 + row_bytes]);
                        }
                    }
                }

                CFRelease(cf_data);
                CFRelease(img);
                self.width = w as u32;
                self.height = h as u32;
                Ok((self.width, self.height))
            }
        }
    }
}
