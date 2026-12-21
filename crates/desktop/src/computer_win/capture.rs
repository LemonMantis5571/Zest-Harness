//! Native `Windows.Graphics.Capture` + D3D11 staging readback + WIC JPEG 0.7.
//! 1:1 port of `freefall/clients/windows/src/win/capture.rs`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::Interface;
use zest_core::computer::{CapturePlan, CaptureScope, Frame, FrameGuard, TargetBinding};

use super::frame::{self, Bgra, Layer};
use super::jpeg::Jpeg;
use super::probe::{self, MonitorHandle};
use super::winlist;

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(2);

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("capture: {what}: {e}")
}

struct D3d {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
}

impl D3d {
    fn new() -> Result<D3d, String> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(err("D3D11 device"))?;
        let device = device.ok_or("capture: no D3D11 device")?;
        let context = context.ok_or("capture: no D3D11 context")?;
        let guard: ID3D11Multithread = context.cast().map_err(err("D3D11 multithread"))?;
        let _ = unsafe { guard.SetMultithreadProtected(true) };
        let dxgi: IDXGIDevice = device.cast().map_err(err("DXGI device"))?;
        let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|i| i.cast())
            .map_err(err("WinRT device"))?;
        Ok(D3d {
            device,
            context,
            winrt,
        })
    }

    fn read(&self, texture: &ID3D11Texture2D, size: SizeInt32) -> Result<Bgra, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let mut staging: Option<ID3D11Texture2D> = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .map_err(err("staging texture"))?;
            let staging = staging.ok_or("capture: no staging texture")?;
            self.context.CopyResource(&staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(err("map"))?;
            let w = (size.Width.max(1) as u32).min(desc.Width);
            let h = (size.Height.max(1) as u32).min(desc.Height);
            let pitch = mapped.RowPitch as usize;
            let row = w as usize * 4;
            let img = if mapped.pData.is_null() || h == 0 || row == 0 || pitch < row {
                Err("capture: short texture readback".into())
            } else {
                let len = pitch * (h as usize - 1) + row;
                let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, len);
                Bgra::from_rows(w, h, pitch, bytes)
            };
            self.context.Unmap(&staging, 0);
            img
        }
    }
}

struct Stream {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    last: Option<Bgra>,
}

impl Stream {
    fn open(d3d: &D3d, item: GraphicsCaptureItem) -> Result<Stream, String> {
        let size = item.Size().map_err(err("item size"))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d.winrt, FORMAT, 2, size)
            .map_err(err("frame pool"))?;
        let session = pool.CreateCaptureSession(&item).map_err(err("session"))?;
        // Hide the cursor only if desired? Freefall keeps cursor visible or draws it; default WGC captures cleanly.
        session.StartCapture().map_err(err("start"))?;
        Ok(Stream {
            pool,
            session,
            size,
            last: None,
        })
    }

    fn latest(&mut self, d3d: &D3d) -> Result<&Bgra, String> {
        let deadline = Instant::now()
            + if self.last.is_none() {
                FIRST_FRAME_WAIT
            } else {
                Duration::ZERO
            };
        loop {
            let mut newest = None;
            while let Ok(f) = self.pool.TryGetNextFrame() {
                if let Some(old) = newest.replace(f) {
                    let _ = old.Close();
                }
            }
            if let Some(f) = newest {
                let content = f.ContentSize().map_err(err("content size"))?;
                if !frame::has_pixels(content.Width, content.Height) {
                    let _ = f.Close();
                } else {
                    let surface = f.Surface().map_err(err("surface"))?;
                    let access: IDirect3DDxgiInterfaceAccess =
                        surface.cast().map_err(err("surface access"))?;
                    let texture: ID3D11Texture2D =
                        unsafe { access.GetInterface() }.map_err(err("texture"))?;
                    let img = d3d.read(&texture, content);
                    let _ = f.Close();
                    if content.Width != self.size.Width || content.Height != self.size.Height {
                        self.pool
                            .Recreate(&d3d.winrt, FORMAT, 2, content)
                            .map_err(err("recreate"))?;
                        self.size = content;
                    }
                    self.last = Some(img?);
                }
            }
            if self.last.is_some() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.last
            .as_ref()
            .ok_or_else(|| "capture: Windows.Graphics.Capture sent no frame".into())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub struct WinCapture {
    d3d: D3d,
    jpeg: Jpeg,
    monitors: Vec<MonitorHandle>,
    /// Open streams: monitors keyed by -(display_id), windows by HWND.
    streams: HashMap<isize, Stream>,
    /// Last fitted BGRA image, retained for fast `inspect` zoomed crops.
    last_frame: Option<Bgra>,
}

impl WinCapture {
    pub fn new() -> Result<WinCapture, String> {
        let mut session = 0u32;
        let session = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }
            .ok()
            .map(|_| session);
        let supported = GraphicsCaptureSession::IsSupported()
            .map_err(|e| format!("{} ({:#010x})", e.message(), e.code().0));
        if let Some(why) = frame::capture_unavailable(session, supported) {
            return Err(why);
        }
        let monitors = probe::raw_monitors();
        if monitors.is_empty() {
            return Err("capture: no monitor found".into());
        }
        Ok(WinCapture {
            d3d: D3d::new()?,
            jpeg: Jpeg::new()?,
            monitors,
            streams: HashMap::new(),
            last_frame: None,
        })
    }

    fn interop() -> Result<IGraphicsCaptureItemInterop, String> {
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(err("interop"))
    }

    pub fn refresh_layout(&mut self) {
        let fresh = probe::raw_monitors();
        if fresh.is_empty() {
            return;
        }
        let old_pairs: Vec<(isize, [i32; 4])> = self
            .monitors
            .iter()
            .map(|m| (m.handle.0 as isize, m.rect))
            .collect();
        let new_pairs: Vec<(isize, [i32; 4])> = fresh
            .iter()
            .map(|m| (m.handle.0 as isize, m.rect))
            .collect();
        for key in winlist::stale_monitor_keys(&old_pairs, &new_pairs) {
            self.streams.remove(&key);
        }
        self.monitors = fresh;
    }

    pub fn display_bounds(&mut self, display_id: u32) -> Option<[f64; 4]> {
        self.refresh_layout();
        let m = self.monitors.get(display_id.checked_sub(1)? as usize)?;
        Some([
            m.rect[0] as f64,
            m.rect[1] as f64,
            (m.rect[2] - m.rect[0]) as f64,
            (m.rect[3] - m.rect[1]) as f64,
        ])
    }

    fn monitor_stream(&mut self, display_id: u32) -> Result<(&Bgra, [i32; 4]), String> {
        self.refresh_layout();
        let m = *self
            .monitors
            .get(display_id.wrapping_sub(1) as usize)
            .ok_or("capture: unknown display")?;
        let key = -(display_id as isize);
        if !self.streams.contains_key(&key) {
            let item: GraphicsCaptureItem = unsafe { Self::interop()?.CreateForMonitor(m.handle) }
                .map_err(err("monitor item"))?;
            self.streams.insert(key, Stream::open(&self.d3d, item)?);
        }
        let d3d = &self.d3d;
        let img = self.streams.get_mut(&key).unwrap().latest(d3d)?;
        Ok((img, m.rect))
    }

    fn window_image(&mut self, hwnd: isize) -> Result<&Bgra, String> {
        if !self.streams.contains_key(&hwnd) {
            let item: GraphicsCaptureItem =
                unsafe { Self::interop()?.CreateForWindow(probe::hwnd(hwnd)) }
                    .map_err(err("window item"))?;
            self.streams.insert(hwnd, Stream::open(&self.d3d, item)?);
        }
        let d3d = &self.d3d;
        self.streams.get_mut(&hwnd).unwrap().latest(d3d)
    }

    /// Pre-open the WGC frame pool on Connect so the very first `observe()`
    /// receives a frame immediately instead of waiting for WGC startup.
    pub fn prewarm(&mut self, scope: CaptureScope) {
        match scope {
            CaptureScope::FullScreen { display_id } => {
                let _ = self.monitor_stream(display_id);
            }
            CaptureScope::Private { target } => {
                let live_windows = probe::windows();
                let order = winlist::paint_order(&live_windows, target);
                for (hwnd, _) in order {
                    let _ = self.window_image(hwnd);
                }
            }
        }
    }

    /// Capture one frame obeying `plan` and fail-closed `FrameGuard`.
    pub fn grab(&mut self, plan: &CapturePlan, timestamp_s: f64) -> Result<Frame, String> {
        let guard = FrameGuard::new(plan.scope);
        match plan.scope {
            CaptureScope::FullScreen { display_id } => {
                let (img, rect) = self.monitor_stream(display_id)?;
                let mut cropped = frame::crop(img, [rect[0] as f64, rect[1] as f64], plan.region)?;
                if !plan.masks.is_empty() {
                    cropped.apply_masks([plan.region[0], plan.region[1]], &plan.masks);
                }
                guard.verify(None)?;
                self.finish_frame(cropped, plan.region, display_id, None, timestamp_s)
            }
            CaptureScope::Private { target } => {
                let live_windows = probe::windows();
                let order = winlist::paint_order(&live_windows, target);
                if order.is_empty() {
                    return Err("capture: bound window is not visible on screen".into());
                }
                // Drop stale window streams, keeping monitor streams intact.
                let live_hwnds: Vec<isize> = order.iter().map(|(h, _)| *h).collect();
                self.streams.retain(|k, _| *k < 0 || live_hwnds.contains(k));

                let mut captured: Vec<(Bgra, [f64; 4])> = Vec::new();
                for (hwnd, rect) in order {
                    let (pid, _) = probe::owner_of(probe::hwnd(hwnd));
                    if pid != target.pid
                        || (target.start_time != 0
                            && probe::start_time(pid) != Some(target.start_time))
                    {
                        return Err("capture: bound window changed owner".into());
                    }
                    let img = self.window_image(hwnd)?.clone();
                    // Re-verify owner after capture (Store frames can re-attribute mid-grab).
                    let (pid_after, _) = probe::owner_of(probe::hwnd(hwnd));
                    if pid_after != target.pid
                        || (target.start_time != 0
                            && probe::start_time(pid_after) != Some(target.start_time))
                    {
                        self.streams.remove(&hwnd);
                        continue;
                    }
                    captured.push((img, rect));
                }
                if captured.is_empty() {
                    return Err("capture: no visible window of the bound app".into());
                }
                let layers: Vec<Layer<'_>> = captured
                    .iter()
                    .map(|(image, rect)| Layer {
                        image,
                        origin: [rect[0], rect[1]],
                        keep: *rect,
                    })
                    .collect();
                let mut img = frame::composite(plan.region, &layers);
                if !plan.masks.is_empty() {
                    img.apply_masks([plan.region[0], plan.region[1]], &plan.masks);
                }
                guard.verify(Some(target))?;
                self.finish_frame(img, plan.region, 0, Some(target), timestamp_s)
            }
        }
    }

    fn finish_frame(
        &mut self,
        img: Bgra,
        region: [f64; 4],
        display_id: u32,
        owner: Option<TargetBinding>,
        timestamp_s: f64,
    ) -> Result<Frame, String> {
        let fitted = frame::fit(img, frame::MAX_EDGE);
        let thumb = fitted.thumbnail();
        let jpeg = self.jpeg.encode(&fitted)?;
        let width = fitted.width;
        let height = fitted.height;
        self.last_frame = Some(fitted);
        Ok(Frame {
            jpeg,
            width,
            height,
            region,
            display_id,
            owner,
            timestamp_s,
            thumb,
        })
    }

    /// Crop a sub-region `[x, y, w, h]` (in fitted frame pixels) from the latest
    /// captured frame and encode it as a sharp JPEG for Freefall's `inspect`.
    pub fn crop_latest_jpeg(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>, String> {
        let src = self
            .last_frame
            .as_ref()
            .ok_or("inspect: no frame captured yet")?;
        let cropped = src.crop_pixels(x, y, w, h)?;
        self.jpeg.encode(&cropped)
    }
}
