use anyhow::Result;
use prism_proto::DirtyRect;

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
    MacSck(mac_impl::MacSckCapturer),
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
            Ok(Self::MacSck(mac_impl::MacSckCapturer::new(monitor_index)?))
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
            Self::MacSck(c) => (c.width, c.height),
            Self::TestPattern(c) => (c.width, c.height),
        }
    }

    /// Capture next frame into a caller-reused BGRA buffer (eliminates 885 MB/s per-frame heap zero-fill!).
    /// Returns `Ok(None)` when no desktop update occurred within `timeout_ms`.
    #[allow(dead_code)]
    pub fn capture_into(
        &mut self,
        timeout_ms: u32,
        out_bgra: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32)>> {
        Ok(self
            .capture_into_with_dirty(timeout_ms, out_bgra)?
            .map(|(w, h, _)| (w, h)))
    }

    /// Capture next frame along with optional OS-reported dirty rectangles (when supported, e.g. DXGI).
    /// `dirty_rects = None` indicates callers should fall back to full-frame diffing.
    pub fn capture_into_with_dirty(
        &mut self,
        timeout_ms: u32,
        out_bgra: &mut Vec<u8>,
    ) -> Result<Option<(u32, u32, Option<Vec<DirtyRect>>)>> {
        match self {
            #[cfg(windows)]
            Self::Dxgi(c) => c.capture_into_with_dirty(timeout_ms, out_bgra),
            #[cfg(windows)]
            Self::Gdi(c) => Ok(Some({
                let (w, h) = c.capture_into(out_bgra)?;
                (w, h, None)
            })),
            #[cfg(target_os = "macos")]
            Self::MacSck(c) => Ok(c.capture_into(timeout_ms, out_bgra)?.map(|(w, h)| (w, h, None))),
            Self::TestPattern(c) => {
                let (w, h) = c.next_frame_into(out_bgra);
                Ok(Some((w, h, None)))
            }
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
    use prism_proto::DirtyRect;
    use tracing::{info, warn};
    use windows::core::Interface;
    use windows::Win32::Foundation::RECT;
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
        DXGI_OUTDUPL_MOVE_RECT,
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

        pub fn capture_into_with_dirty(
            &mut self,
            timeout_ms: u32,
            bgra: &mut Vec<u8>,
        ) -> Result<Option<(u32, u32, Option<Vec<DirtyRect>>)>> {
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

                // Query OS-reported dirty rects & move rects while the frame is acquired
                let dirty_rects = if frame_info.TotalMetadataBufferSize > 0 {
                    let mut rects = Vec::<DirtyRect>::new();
                    let max_bytes = frame_info.TotalMetadataBufferSize as usize;

                    let move_cap = max_bytes / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                    if move_cap > 0 {
                        let mut move_buf = vec![DXGI_OUTDUPL_MOVE_RECT::default(); move_cap];
                        let mut move_bytes = 0u32;
                        if self
                            .duplication
                            .GetFrameMoveRects(
                                (move_buf.len() * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>())
                                    as u32,
                                move_buf.as_mut_ptr(),
                                &mut move_bytes,
                            )
                            .is_ok()
                        {
                            let count =
                                move_bytes as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                            for m in &move_buf[..count] {
                                let r = m.DestinationRect;
                                if r.right > r.left && r.bottom > r.top {
                                    rects.push(DirtyRect {
                                        x: r.left.max(0) as u32,
                                        y: r.top.max(0) as u32,
                                        width: (r.right - r.left).max(0) as u32,
                                        height: (r.bottom - r.top).max(0) as u32,
                                    });
                                }
                            }
                        }
                    }

                    let dirty_cap = max_bytes / std::mem::size_of::<RECT>();
                    if dirty_cap > 0 {
                        let mut dirty_buf = vec![RECT::default(); dirty_cap];
                        let mut dirty_bytes = 0u32;
                        if self
                            .duplication
                            .GetFrameDirtyRects(
                                (dirty_buf.len() * std::mem::size_of::<RECT>()) as u32,
                                dirty_buf.as_mut_ptr(),
                                &mut dirty_bytes,
                            )
                            .is_ok()
                        {
                            let count = dirty_bytes as usize / std::mem::size_of::<RECT>();
                            for r in &dirty_buf[..count] {
                                if r.right > r.left && r.bottom > r.top {
                                    rects.push(DirtyRect {
                                        x: r.left.max(0) as u32,
                                        y: r.top.max(0) as u32,
                                        width: (r.right - r.left).max(0) as u32,
                                        height: (r.bottom - r.top).max(0) as u32,
                                    });
                                }
                            }
                        }
                    }

                    if rects.is_empty() {
                        None
                    } else {
                        Some(rects)
                    }
                } else {
                    None
                };

                let result = (|| -> Result<(u32, u32, Option<Vec<DirtyRect>>)> {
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
                    Ok((desc.Width, desc.Height, dirty_rects))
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
    use std::time::{Duration, Instant};

    extern "C" {
        fn prism_sck_start(
            monitor_index: u32,
            out_w: *mut u32,
            out_h: *mut u32,
            err_buf: *mut std::ffi::c_char,
            err_cap: usize,
        ) -> *mut c_void;
        fn prism_sck_poll(
            handle: *mut c_void,
            dst: *mut u8,
            dst_cap: usize,
            out_w: *mut u32,
            out_h: *mut u32,
            last_seq: *mut u64,
        ) -> i32;
        fn prism_sck_stop(handle: *mut c_void);
    }

    pub struct MacSckCapturer {
        handle: *mut c_void,
        pub width: u32,
        pub height: u32,
        last_seq: u64,
    }

    unsafe impl Send for MacSckCapturer {}

    impl MacSckCapturer {
        pub fn new(monitor_index: u32) -> Result<Self> {
            let mut w = 0u32;
            let mut h = 0u32;
            let mut err_buf = [0u8; 256];
            let handle = unsafe {
                prism_sck_start(
                    monitor_index,
                    &mut w,
                    &mut h,
                    err_buf.as_mut_ptr() as *mut std::ffi::c_char,
                    err_buf.len(),
                )
            };
            if handle.is_null() || w == 0 || h == 0 {
                let end = err_buf.iter().position(|&b| b == 0).unwrap_or(err_buf.len());
                let detail = String::from_utf8_lossy(&err_buf[..end]).to_string();
                return Err(anyhow!(
                    "ScreenCaptureKit failed ({detail})"
                ));
            }
            tracing::info!(monitor_index, width = w, height = h, "Initialized macOS ScreenCaptureKit 60fps capturer");
            Ok(Self {
                handle,
                width: w,
                height: h,
                last_seq: 0,
            })
        }

        pub fn capture_into(
            &mut self,
            timeout_ms: u32,
            out_bgra: &mut Vec<u8>,
        ) -> Result<Option<(u32, u32)>> {
            let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(4) as u64);
            let needed = (self.width as usize) * (self.height as usize) * 4;
            if out_bgra.len() < needed {
                out_bgra.resize(needed, 0);
            }
            loop {
                let mut w = self.width;
                let mut h = self.height;
                let rc = unsafe {
                    prism_sck_poll(
                        self.handle,
                        out_bgra.as_mut_ptr(),
                        out_bgra.len(),
                        &mut w,
                        &mut h,
                        &mut self.last_seq,
                    )
                };
                if rc == 1 {
                    self.width = w;
                    self.height = h;
                    out_bgra.truncate((w as usize) * (h as usize) * 4);
                    return Ok(Some((w, h)));
                } else if rc == -1 && w > 0 && h > 0 {
                    // Resize buffer to match updated display dimensions and retry immediately
                    self.width = w;
                    self.height = h;
                    out_bgra.resize((w as usize) * (h as usize) * 4, 0);
                    continue;
                } else if rc == -2 {
                    return Err(anyhow!("ScreenCaptureKit stream stopped"));
                }
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    impl Drop for MacSckCapturer {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe { prism_sck_stop(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }
}
