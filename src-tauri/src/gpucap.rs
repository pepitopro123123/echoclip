//! Zero-copy screen recorder (Windows):
//! DXGI Desktop Duplication (GPU texture) -> D3D11 video processor BGRA->NV12 (GPU)
//! -> Media Foundation hardware H.264 encoder (AMD/NVIDIA/Intel MFT, async) -> named pipe -> ffmpeg (mux only).
//! Frames never leave the GPU until they are compressed.
//! Also: any monitor, one window only (Windows.Graphics.Capture), HDR monitors (scRGB -> SDR shader),
//! H.264 / HEVC / AV1, and the encoder is picked on the capture GPU (adapter LUID) so NVIDIA works too.

use std::mem::ManuallyDrop;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use crate::darkcap::DarkCap;
use crate::encsteps::Step;

use windows::core::{Interface, GUID, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
#[allow(unused_imports)]
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Pipes::*;
use windows::core::VARIANT;

pub type Log = fn(&str);

/// Owned named-pipe server handle (raw value so it can cross threads).
pub struct Pipe(pub isize);

pub fn create_pipe(name: &str) -> Result<Pipe, String> {
    let h = unsafe { // SAFETY: a Win32 call with an HSTRING that lives through it; the handle is checked below.
        CreateNamedPipeW(
            &HSTRING::from(name),
            PIPE_ACCESS_OUTBOUND,
            PIPE_TYPE_BYTE | PIPE_WAIT,
            1,
            4 << 20,
            4 << 20,
            0,
            None,
        )
    };
    if h.is_invalid() {
        return Err(format!("CreateNamedPipe failed: {:?}", unsafe { GetLastError() })); // SAFETY: GetLastError only reads this thread's last error.
    }
    Ok(Pipe(h.0 as isize))
}

/// 17 Nov 2026: the Media Foundation encoder the zero-copy pipeline runs on ("Intel® Quick Sync Video H.264 Encoder
/// MFT", ...), for the anonymous performance numbers (specs.rs): which driver's encoder a PC with high CPU really uses.
pub static ENCODER_NAME: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Live counters for the health check: frames sent to the encoder, and frames that were late
/// (the capture loop fell more than 2 frames behind real time, i.e. the GPU / game was too busy).
pub static FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Frames the recording really lost: how far the capture loop fell behind, counted once per stall (LATE also counts
/// every frame while it catches up).
pub static LOST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static LATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// unix ms of the last video packet handed to ffmpeg (0 = not running). Set when ffmpeg connects and after every
/// frame written to its pipe: a write that never returns means ffmpeg stopped taking the picture while the sound
/// still flows (19 Dec 2026: one 5 GB audio-only segment, every save failed with "dimensions not set").
pub static VIDEO_WROTE_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn e<E: std::fmt::Display>(ctx: &'static str) -> impl FnOnce(E) -> String {
    move |err| format!("{ctx}: {err}")
}

/// What to record and how (from the app settings).
#[derive(Clone)]
pub struct Opts {
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub gop: u32,
    /// 0 = native height
    pub target_h: u32,
    /// monitor device name ("\\.\DISPLAY2"); "" = primary
    pub monitor: String,
    /// "h264" | "hevc" | "av1"
    pub codec: String,
    /// smart bitrate: constant quality capped at bitrate_mbps (calm moments use far fewer bits), else CBR
    pub smart_bitrate: bool,
    /// 0-100, higher = sharper
    pub smart_quality: u32,
    /// a recording's own rate control (Settings > Quality > Recording); mode "" = smart bitrate / CBR as above
    pub rc: crate::settings::RateCtl,
    /// window to record (HWND as isize); 0 = whole monitor
    pub window: isize,
    /// draw the mouse pointer into the video (Desktop Duplication leaves it out; games that hide it stay clean)
    pub cursor: bool,
    /// each frame goes to ffmpeg with the time its picture was taken (framepipe.rs); false = the bare stream
    pub timed: bool,
}

/// A monitor for the settings list.
pub struct MonitorInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub hdr: bool,
}

struct OutputSel {
    adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
    width: u32,
    height: u32,
    hdr: bool,
    name: String,
    /// index of the output on its adapter (ffmpeg ddagrab output_idx)
    idx: u32,
}

pub(crate) fn wide(s: &[u16]) -> String {
    let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..n])
}

fn all_outputs() -> Result<Vec<(OutputSel, bool)>, String> {
    unsafe { // SAFETY: DXGI factory / adapter / output calls on COM objects this function owns.
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(e("CreateDXGIFactory1"))?;
        let mut v = Vec::new();
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0;
            while let Ok(out) = adapter.EnumOutputs(o) {
                o += 1;
                let Ok(desc) = out.GetDesc() else { continue };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let r = desc.DesktopCoordinates;
                let (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
                let Ok(out1) = out.cast::<IDXGIOutput1>() else { continue };
                let hdr = out
                    .cast::<IDXGIOutput6>()
                    .ok()
                    .and_then(|o6| o6.GetDesc1().ok())
                    .map_or(false, |d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
                let primary = r.left == 0 && r.top == 0;
                v.push((OutputSel { adapter: adapter.clone(), output: out1, width: w, height: h, hdr, name: wide(&desc.DeviceName), idx: o - 1 }, primary));
            }
            a += 1;
        }
        Ok(v)
    }
}

/// Monitors for Settings > Video.
pub fn list_monitors() -> Vec<MonitorInfo> {
    all_outputs()
        .unwrap_or_default()
        .into_iter()
        .map(|(o, primary)| MonitorInfo { name: o.name, width: o.width, height: o.height, primary, hdr: o.hdr })
        .collect()
}

/// PCI vendor of the GPU that drives a monitor (0x1002 AMD, 0x10DE NVIDIA, 0x8086 Intel; 0 = unknown).
/// The CPU fallback tries that vendor's ffmpeg encoder first (it used to try AMD's on every PC).
pub fn monitor_vendor(name: &str) -> u32 {
    pick_output(name).ok().and_then(|o| unsafe { o.adapter.GetDesc1().ok() }).map_or(0, |d| d.VendorId) // SAFETY: GetDesc1 on an adapter this function owns.
}

/// ddagrab output index of a monitor (CPU fallback modes).
pub fn output_index(name: &str) -> u32 {
    pick_output(name).map(|o| o.idx).unwrap_or(0)
}

/// The chosen monitor (by device name), else the primary one, else the first.
fn pick_output(name: &str) -> Result<OutputSel, String> {
    let mut v = all_outputs()?;
    if let Some(i) = v.iter().position(|(o, _)| !name.is_empty() && o.name.eq_ignore_ascii_case(name)) {
        return Ok(v.swap_remove(i).0);
    }
    if let Some(i) = v.iter().position(|(_, p)| *p) {
        return Ok(v.swap_remove(i).0);
    }
    v.into_iter().next().map(|x| x.0).ok_or_else(|| "No monitor found".to_string())
}

/// Windows "SDR content brightness" for an HDR monitor, as a multiplier from scRGB to SDR (1.0 = 80 nits).
fn sdr_scale(device_name: &str) -> f32 {
    use windows::Win32::Devices::Display::*;
    unsafe { // SAFETY: the path and mode buffers are sized from GetDisplayConfigBufferSizes and outlive the calls.
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS {
            return 0.4;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None) != ERROR_SUCCESS {
            return 0.4;
        }
        for p in &paths[..np as usize] {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = p.sourceInfo.adapterId;
            src.header.id = p.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 || !wide(&src.viewGdiDeviceName).eq_ignore_ascii_case(device_name) {
                continue;
            }
            let mut wl = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            wl.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
            wl.header.size = std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
            wl.header.adapterId = p.targetInfo.adapterId;
            wl.header.id = p.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut wl.header) == 0 && wl.SDRWhiteLevel > 0 {
                // SDRWhiteLevel: 1000 = 80 nits
                return (1000.0 / wl.SDRWhiteLevel as f32).clamp(0.05, 1.0);
            }
        }
        0.4
    }
}

/// HDR desktop (scRGB half-float) -> SDR BGRA, drawn with a tiny shader so colours don't come out washed out.
struct HdrConv {
    fp16: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    rtv: ID3D11RenderTargetView,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    samp: ID3D11SamplerState,
    cb: ID3D11Buffer,
    w: u32,
    h: u32,
}

const HDR_HLSL: &str = r#"
Texture2D t : register(t0); SamplerState s : register(s0);
cbuffer C : register(b0) { float scale; float3 pad; };
struct V { float4 p : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) { V o; o.uv = float2((id << 1) & 2, id & 2); o.p = float4(o.uv * float2(2, -2) + float2(-1, 1), 0, 1); return o; }
float3 enc(float3 c) { return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(abs(c), 1.0 / 2.4) - 0.055; }
float4 ps(V i) : SV_Target {
    float3 c = max(t.Sample(s, i.uv).rgb * scale, 0);
    float m = max(c.r, max(c.g, c.b));
    if (m > 0.8) { float n = 0.8 + 0.2 * (1 - exp(-(m - 0.8) / 0.2)); c *= n / m; }   // soft roll-off of HDR highlights
    return float4(enc(saturate(c)), 1);
}
"#;

unsafe fn compile(src: &str, entry: &str, target: &str) -> Result<ID3DBlob, String> { // SAFETY: callers pass HLSL text; the CStrings and the source slice outlive D3DCompile.
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    let mut code = None;
    let mut errs = None;
    let entry = std::ffi::CString::new(entry).unwrap();
    let target = std::ffi::CString::new(target).unwrap();
    let r = D3DCompile(
        src.as_ptr() as *const _,
        src.len(),
        windows::core::PCSTR::null(),
        None,
        None,
        windows::core::PCSTR(entry.as_ptr() as *const u8),
        windows::core::PCSTR(target.as_ptr() as *const u8),
        0,
        0,
        &mut code,
        Some(&mut errs),
    );
    if r.is_err() {
        let msg = errs
            .map(|b: ID3DBlob| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).to_string())
            .unwrap_or_default();
        return Err(format!("shader: {msg}"));
    }
    code.ok_or_else(|| "shader: no code".into())
}

unsafe fn blob(b: &ID3DBlob) -> &[u8] { // SAFETY: the blob is alive for the returned slice's lifetime and GetBufferSize is its length.
    std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
}

impl HdrConv {
    fn new(device: &ID3D11Device, bgra: &ID3D11Texture2D, w: u32, h: u32, scale: f32) -> Result<Self, String> {
        unsafe { // SAFETY: D3D11 calls on the device and textures passed in, all alive for this call.
            let td = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut fp16 = None;
            device.CreateTexture2D(&td, None, Some(&mut fp16)).map_err(e("CreateTexture2D fp16"))?;
            let fp16 = fp16.ok_or("no fp16 tex")?;
            let mut srv = None;
            device.CreateShaderResourceView(&fp16, None, Some(&mut srv)).map_err(e("SRV"))?;
            let mut rtv = None;
            device.CreateRenderTargetView(bgra, None, Some(&mut rtv)).map_err(e("RTV"))?;
            let vsb = compile(HDR_HLSL, "vs", "vs_4_0")?;
            let psb = compile(HDR_HLSL, "ps", "ps_4_0")?;
            let mut vs = None;
            device.CreateVertexShader(blob(&vsb), None, Some(&mut vs)).map_err(e("VS"))?;
            let mut ps = None;
            device.CreatePixelShader(blob(&psb), None, Some(&mut ps)).map_err(e("PS"))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut samp = None;
            device.CreateSamplerState(&sd, Some(&mut samp)).map_err(e("sampler"))?;
            let data = [scale, 0.0, 0.0, 0.0];
            let bd = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA { pSysMem: data.as_ptr() as *const _, SysMemPitch: 0, SysMemSlicePitch: 0 };
            let mut cb = None;
            device.CreateBuffer(&bd, Some(&init), Some(&mut cb)).map_err(e("cbuffer"))?;
            Ok(HdrConv {
                fp16,
                srv: srv.ok_or("no srv")?,
                rtv: rtv.ok_or("no rtv")?,
                vs: vs.ok_or("no vs")?,
                ps: ps.ok_or("no ps")?,
                samp: samp.ok_or("no sampler")?,
                cb: cb.ok_or("no cbuffer")?,
                w,
                h,
            })
        }
    }

    /// fp16 (already filled) -> bgra
    fn draw(&self, ctx: &ID3D11DeviceContext) {
        unsafe { // SAFETY: D3D11 calls on this context and this struct's own views and shaders.
            ctx.OMSetRenderTargets(Some(&[Some(self.rtv.clone())]), None);
            let vp = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: self.w as f32, Height: self.h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetShaderResources(0, Some(&[Some(self.srv.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.samp.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.Draw(3, 0);
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
    }
}

const CURSOR_HLSL: &str = r#"
Texture2D t : register(t0); SamplerState s : register(s0);
struct V { float4 p : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) { V o; o.uv = float2((id << 1) & 2, id & 2); o.p = float4(o.uv * float2(2, -2) + float2(-1, 1), 0, 1); return o; }
float4 ps(V i) : SV_Target { return t.Sample(s, i.uv); }
"#;

/// The mouse pointer on top of whole-monitor recordings. Desktop Duplication hands it over separately
/// (position + shape); it is drawn onto a copy of the frame right before the NV12 conversion, so the
/// captured frame itself stays clean when only the mouse moves. Invert-style pointers (text I-beam)
/// are drawn as a real colour inversion with a second blend pass.
struct CursorDraw {
    comp: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    view: ID3D11VideoProcessorInputView,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    samp: ID3D11SamplerState,
    blend: ID3D11BlendState,
    blend_inv: ID3D11BlendState,
    opaque: ID3D11BlendState,
    /// normal pixels (straight alpha) and "invert the screen here" pixels
    norm: Option<ID3D11ShaderResourceView>,
    inv: Option<ID3D11ShaderResourceView>,
    w: u32,
    h: u32,
    x: i32,
    y: i32,
    visible: bool,
    buf: Vec<u8>,
    /// screen size + since when the pointer sits (still) in the middle: games that lock a visible pointer to the
    /// centre while you play (mouse-look) shouldn't show it
    sw: i32,
    sh: i32,
    mid_since: Option<std::time::Instant>,
}

impl CursorDraw {
    fn new(device: &ID3D11Device, vdev: &ID3D11VideoDevice, venum: &ID3D11VideoProcessorEnumerator, w: u32, h: u32) -> Result<Self, String> {
        let (sw, sh) = (w, h);
        unsafe { // SAFETY: D3D11 calls on the device passed in and textures made here.
            let comp = bgra_tex(device, w, h)?;
            let mut rtv = None;
            device.CreateRenderTargetView(&comp, None, Some(&mut rtv)).map_err(e("cursor RTV"))?;
            let view = in_view(vdev, venum, &comp)?;
            let vsb = compile(CURSOR_HLSL, "vs", "vs_4_0")?;
            let psb = compile(CURSOR_HLSL, "ps", "ps_4_0")?;
            let mut vs = None;
            device.CreateVertexShader(blob(&vsb), None, Some(&mut vs)).map_err(e("cursor VS"))?;
            let mut ps = None;
            device.CreatePixelShader(blob(&psb), None, Some(&mut ps)).map_err(e("cursor PS"))?;
            let sd = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut samp = None;
            device.CreateSamplerState(&sd, Some(&mut samp)).map_err(e("cursor sampler"))?;
            let mk = |on: bool, src: D3D11_BLEND, dst: D3D11_BLEND| -> Result<ID3D11BlendState, String> {
                let rt = D3D11_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: on.into(),
                    SrcBlend: src,
                    DestBlend: dst,
                    BlendOp: D3D11_BLEND_OP_ADD,
                    SrcBlendAlpha: D3D11_BLEND_ZERO,
                    DestBlendAlpha: D3D11_BLEND_ONE,
                    BlendOpAlpha: D3D11_BLEND_OP_ADD,
                    RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                };
                let bd = D3D11_BLEND_DESC { AlphaToCoverageEnable: FALSE, IndependentBlendEnable: FALSE, RenderTarget: [rt; 8] };
                let mut b = None;
                device.CreateBlendState(&bd, Some(&mut b)).map_err(e("blend state"))?;
                b.ok_or_else(|| "no blend state".to_string())
            };
            Ok(CursorDraw {
                comp,
                rtv: rtv.ok_or("no cursor rtv")?,
                view,
                vs: vs.ok_or("no cursor vs")?,
                ps: ps.ok_or("no cursor ps")?,
                samp: samp.ok_or("no cursor sampler")?,
                // out = src * srcA + dst * (1 - srcA)
                blend: mk(true, D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_INV_SRC_ALPHA)?,
                // out = src * (1 - dst) + dst * (1 - srcA): white opaque pixel = inverted screen, clear pixel = unchanged
                blend_inv: mk(true, D3D11_BLEND_INV_DEST_COLOR, D3D11_BLEND_INV_SRC_ALPHA)?,
                opaque: mk(false, D3D11_BLEND_ONE, D3D11_BLEND_ZERO)?,
                norm: None,
                inv: None,
                w: 0,
                h: 0,
                x: 0,
                y: 0,
                visible: false,
                buf: Vec::new(),
                sw: sw as i32,
                sh: sh as i32,
                mid_since: None,
            })
        }
    }

    fn showing(&self) -> bool {
        let parked = self.mid_since.is_some_and(|t| t.elapsed().as_millis() > 1000);
        self.visible && !parked && self.w > 0 && (self.norm.is_some() || self.inv.is_some())
    }

    /// New position / shape from this frame's info (call before ReleaseFrame).
    unsafe fn update(&mut self, device: &ID3D11Device, dup: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO) { // SAFETY: callers pass the duplication the frame info came from; the shape buffer is resized to the size it asks for.
        if info.LastMouseUpdateTime != 0 {
            self.visible = info.PointerPosition.Visible.as_bool();
            self.x = info.PointerPosition.Position.x;
            self.y = info.PointerPosition.Position.y;
            let mid = (self.x - self.sw / 2).abs() <= 8 && (self.y - self.sh / 2).abs() <= 8;
            if !mid {
                self.mid_since = None;
            } else if self.mid_since.is_none() {
                self.mid_since = Some(std::time::Instant::now());
            }
        }
        if info.PointerShapeBufferSize == 0 {
            return;
        }
        self.buf.resize(info.PointerShapeBufferSize as usize, 0);
        let mut need = 0u32;
        let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        if dup.GetFramePointerShape(self.buf.len() as u32, self.buf.as_mut_ptr() as *mut _, &mut need, &mut si).is_err() {
            return;
        }
        let _ = self.set_shape(device, &si);
    }

    /// Pointer bitmap -> two BGRA textures (normal pixels, inverting pixels).
    unsafe fn set_shape(&mut self, device: &ID3D11Device, si: &DXGI_OUTDUPL_POINTER_SHAPE_INFO) -> Result<(), String> { // SAFETY: callers pass the shape info GetFramePointerShape filled in; reads stay inside self.buf (checked below).
        let mono = si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        let (w, h, pitch) = (si.Width as usize, if mono { si.Height as usize / 2 } else { si.Height as usize }, si.Pitch as usize);
        if w == 0 || h == 0 || w > 256 || h > 256 {
            self.norm = None; self.inv = None; self.w = 0;
            return Ok(());
        }
        let b = &self.buf;
        let mut norm = vec![0u8; w * h * 4];
        let mut inv = vec![0u8; w * h * 4];
        let (mut any_n, mut any_i) = (false, false);
        let px = |v: &mut Vec<u8>, i: usize, bgra: [u8; 4]| v[i * 4..i * 4 + 4].copy_from_slice(&bgra);
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                if mono {
                    let bit = 0x80u8 >> (x % 8);
                    let (ai, xi) = (y * pitch + x / 8, (y + h) * pitch + x / 8);
                    if xi >= b.len() { continue; }
                    let and = b[ai] & bit != 0;
                    let xor = b[xi] & bit != 0;
                    match (and, xor) {
                        (false, false) => { px(&mut norm, i, [0, 0, 0, 255]); any_n = true; }
                        (false, true) => { px(&mut norm, i, [255, 255, 255, 255]); any_n = true; }
                        (true, true) => { px(&mut inv, i, [255, 255, 255, 255]); any_i = true; }
                        (true, false) => {}
                    }
                } else {
                    let o = y * pitch + x * 4;
                    if o + 4 > b.len() { continue; }
                    let (c, a) = ([b[o], b[o + 1], b[o + 2]], b[o + 3]);
                    if si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                        // mask 0: the colour as is; mask 0xFF: XOR with the screen (black = no change)
                        if a == 0 { px(&mut norm, i, [c[0], c[1], c[2], 255]); any_n = true; }
                        else if c != [0, 0, 0] { px(&mut inv, i, [255, 255, 255, 255]); any_i = true; }
                    } else if a > 0 {
                        px(&mut norm, i, [c[0], c[1], c[2], a]);
                        any_n = true;
                    }
                }
            }
        }
        let tex = |data: &[u8]| -> Result<ID3D11ShaderResourceView, String> {
            let td = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let init = D3D11_SUBRESOURCE_DATA { pSysMem: data.as_ptr() as *const _, SysMemPitch: (w * 4) as u32, SysMemSlicePitch: 0 };
            let mut t = None;
            device.CreateTexture2D(&td, Some(&init), Some(&mut t)).map_err(e("cursor texture"))?;
            let t = t.ok_or("no cursor texture")?;
            let mut v = None;
            device.CreateShaderResourceView(&t, None, Some(&mut v)).map_err(e("cursor SRV"))?;
            v.ok_or_else(|| "no cursor srv".to_string())
        };
        self.norm = if any_n { Some(tex(&norm)?) } else { None };
        self.inv = if any_i { Some(tex(&inv)?) } else { None };
        self.w = w as u32;
        self.h = h as u32;
        Ok(())
    }

    /// Frame -> comp, pointer on top.
    fn draw(&self, ctx: &ID3D11DeviceContext, frame: &ID3D11Texture2D) {
        unsafe { // SAFETY: D3D11 calls on this context and this struct's own textures.
            ctx.CopyResource(&self.comp, frame);
            ctx.OMSetRenderTargets(Some(&[Some(self.rtv.clone())]), None);
            let vp = D3D11_VIEWPORT { TopLeftX: self.x as f32, TopLeftY: self.y as f32, Width: self.w as f32, Height: self.h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetSamplers(0, Some(&[Some(self.samp.clone())]));
            if let Some(n) = &self.norm {
                ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
                ctx.PSSetShaderResources(0, Some(&[Some(n.clone())]));
                ctx.Draw(3, 0);
            }
            if let Some(i) = &self.inv {
                ctx.OMSetBlendState(&self.blend_inv, None, 0xffff_ffff);
                ctx.PSSetShaderResources(0, Some(&[Some(i.clone())]));
                ctx.Draw(3, 0);
            }
            ctx.OMSetBlendState(&self.opaque, None, 0xffff_ffff);
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
    }
}

/// Where frames come from: the whole monitor (Desktop Duplication) or one window (Windows.Graphics.Capture).
enum Source {
    Dup { output: IDXGIOutput1, dup: Option<IDXGIOutputDuplication> },
    Win {
        _item: windows::Graphics::Capture::GraphicsCaptureItem,
        pool: windows::Graphics::Capture::Direct3D11CaptureFramePool,
        _session: windows::Graphics::Capture::GraphicsCaptureSession,
        d3d: windows::Graphics::DirectX::Direct3D11::IDirect3DDevice,
        size: windows::Graphics::SizeInt32,
    },
}

#[allow(dead_code)] // video device/enumerator kept alive for the processor
struct Capture {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    src: Source,
    /// adapter LUID, to pick the encoder on the same GPU
    luid: LUID,
    vendor: u32,
    hdr: Option<HdrConv>,
    /// current input size (window captures can change size)
    width: u32,
    height: u32,
    /// encoded (output) size - may be scaled down by the video processor
    out_w: u32,
    out_h: u32,
    bgra: ID3D11Texture2D,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    venum: ID3D11VideoProcessorEnumerator,
    vproc: ID3D11VideoProcessor,
    in_view: ID3D11VideoProcessorInputView,
    nv12: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    /// mouse pointer drawn on top (whole-monitor capture only; window capture lets Windows draw it)
    cursor: Option<CursorDraw>,
    log: Log,
    /// whole-monitor capture: the stuck-picture guard's clock (StaleGuard), how often the duplication was made
    /// again because no new picture came, and when a failed one may be tried again
    stale: StaleGuard,
    stale_redups: u32,
    retry_at: std::time::Instant,
    /// lock watch (24 Nov 2026): when the input desktop was last looked at, whether it's the lock screen / a secure
    /// desktop now, and a second "make it again" shortly after unlocking
    desk_check: std::time::Instant,
    desk_locked: bool,
    redo_at: Option<std::time::Instant>,
    /// duplication errors other than "nothing new" (access lost...), for the log
    dup_errors: u32,
    wait_ms: u32, waited: Option<Duration>, // a look may wait this long for a refresh (vsynclock.rs); how long it did
    /// how long making the capture again took (last, slowest) in ms - in the log lines, so a Send log from a slow PC
    /// shows the real cost (24 Nov 2026: 0.3 ms average on an RX 9070 XT)
    redo_ms: (f64, f64),
}

/// No new picture from the whole-monitor capture for this long = make the duplication again (cheap; a fresh one
/// hands over the current screen at once). 22 Nov 2026: a user's clips showed the Windows lock screen from the day
/// before - the capture stayed stuck on that frame after unlocking until Echo restarted.
/// 24 Nov 2026 (Windows 11, RX 9070 XT): still stuck after a 10 s lock - frozen on the frame before the lock
/// for ~40 s after unlocking, then on a lock-screen frame until the save, and the guard never ran: it only counted
/// "nothing new at all" answers, but every mouse move is a pointer-only answer. Now it counts any answer without a new
/// picture, and the lock itself is watched (input_desktop_normal).
const STALE_REDUP: std::time::Duration = std::time::Duration::from_secs(5);
/// Longest wait between two re-makes while the screen stays still (24 Nov 2026, cheaper before it
/// ships): 5, 10, 20, 40, 60, 60... s - an hour of still desktop = ~60 re-makes, not 720. Locks
/// don't wait for this (input_desktop_normal re-makes at once).
const STALE_MAX: std::time::Duration = std::time::Duration::from_secs(60);
/// A failed re-make (Windows refuses a new duplication, e.g. mid mode switch) is tried again at most this often
/// (was every frame, 60 times a second)
const RETRY_EVERY: std::time::Duration = std::time::Duration::from_millis(200);

/// The stuck-picture guard's clock: when the screen last gave a real new picture, how long to wait before making the
/// capture again, and whether the next picture is just the one a fresh capture always hands over (that one doesn't
/// prove the screen changed, so it doesn't reset the wait).
#[derive(Debug, Clone, Copy)]
struct StaleGuard {
    last_new: std::time::Instant,
    wait: std::time::Duration,
    just_redone: bool,
}

impl StaleGuard {
    fn new(now: std::time::Instant) -> Self {
        StaleGuard { last_new: now, wait: STALE_REDUP, just_redone: false }
    }

    /// a picture with new content came
    fn picture(&mut self, now: std::time::Instant) {
        self.last_new = now;
        if self.just_redone {
            self.just_redone = false;
        } else {
            self.wait = STALE_REDUP;
        }
    }

    /// time to make the capture again?
    fn due(&self, now: std::time::Instant) -> bool {
        now.duration_since(self.last_new) >= self.wait
    }

    /// the capture was made again because nothing new came: wait twice as long next time
    fn redone_stale(&mut self, now: std::time::Instant) {
        self.last_new = now;
        self.just_redone = true;
        self.wait = (self.wait * 2).min(STALE_MAX);
    }

    /// made again for another reason (unlock, lost access): start counting again, keep the wait
    fn redone(&mut self, now: std::time::Instant) {
        self.last_new = now;
        self.just_redone = true;
    }

    /// unlocked: back to the short wait
    fn reset(&mut self, now: std::time::Instant) {
        self.redone(now);
        self.wait = STALE_REDUP;
    }
}

/// The desktop that gets the keyboard and mouse is the normal one ("Default") - not the lock screen, the sign-in
/// screen or a UAC prompt ("Winlogon", which a normal program can't even open). Desktop Duplication can't see those.
fn input_desktop_normal() -> bool {
    use windows::Win32::System::StationsAndDesktops::*;
    unsafe { // SAFETY: Win32 desktop calls with a name buffer sized for them; the handle is closed below.
        let Ok(h) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) else { return false };
        let mut name = [0u16; 64];
        let mut need = 0u32;
        let ok = GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(h.0),
            UOI_NAME,
            Some(name.as_mut_ptr() as *mut _),
            (name.len() * 2) as u32,
            Some(&mut need),
        )
        .is_ok();
        let _ = CloseDesktop(h);
        if !ok {
            // can't tell: count it as normal, the stuck-picture guard still runs
            return true;
        }
        let n = String::from_utf16_lossy(&name);
        n.trim_end_matches('\0').eq_ignore_ascii_case("default")
    }
}

unsafe fn bgra_tex(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D, String> { // SAFETY: callers pass a live device.
    let td = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    device.CreateTexture2D(&td, None, Some(&mut t)).map_err(e("CreateTexture2D bgra"))?;
    t.ok_or_else(|| "no bgra tex".to_string())
}

unsafe fn in_view(vdev: &ID3D11VideoDevice, venum: &ID3D11VideoProcessorEnumerator, tex: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView, String> { // SAFETY: callers pass live D3D11 video objects and a texture made on the same device.
    let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
        FourCC: 0,
        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
    };
    let mut v = None;
    vdev.CreateVideoProcessorInputView(tex, venum, &ivd, Some(&mut v)).map_err(e("VP input view"))?;
    v.ok_or_else(|| "no input view".to_string())
}

/// Start capturing one window with Windows.Graphics.Capture.
unsafe fn window_source(device: &ID3D11Device, hwnd: isize, hdr: bool, cursor: bool) -> Result<(Source, u32, u32), String> { // SAFETY: callers pass a live device and a window handle; WinRT checks the window itself.
    use windows::Graphics::Capture::*;
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        return Err("window capture needs Windows 10 1903 or newer".into());
    }
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(e("capture interop"))?;
    let item: GraphicsCaptureItem = interop.CreateForWindow(HWND(hwnd as _)).map_err(e("CreateForWindow"))?;
    item_source(device, item, hdr, cursor)
}

/// Start capturing a whole monitor with Windows.Graphics.Capture - for when Desktop Duplication refuses: on laptops with
/// two graphics chips it only works from the chip the screen is wired to, and Windows may run Echo on the other one
/// (a log from 3 Dec 2026: RTX 3050 Ti laptop, every mode "DuplicateOutput failed"). This way works across both.
unsafe fn monitor_source(device: &ID3D11Device, output: &IDXGIOutput1, hdr: bool, cursor: bool) -> Result<(Source, u32, u32), String> { // SAFETY: callers pass a live device and an output from the same factory.
    use windows::Graphics::Capture::*;
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        return Err("needs Windows 10 1903 or newer".into());
    }
    let mon = output.GetDesc().map_err(e("output desc"))?.Monitor;
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(e("capture interop"))?;
    let item: GraphicsCaptureItem = interop.CreateForMonitor(mon).map_err(e("CreateForMonitor"))?;
    item_source(device, item, hdr, cursor)
}

/// the frame pool and session for a window or a monitor
unsafe fn item_source(device: &ID3D11Device, item: windows::Graphics::Capture::GraphicsCaptureItem, hdr: bool, cursor: bool) -> Result<(Source, u32, u32), String> { // SAFETY: callers pass a live device; the WinRT objects made here keep their own references.
    use windows::Graphics::Capture::*;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
    let dxgi: IDXGIDevice = device.cast().map_err(e("IDXGIDevice"))?;
    let d3d: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi).map_err(e("WinRT device"))?.cast().map_err(e("IDirect3DDevice"))?;
    let size = item.Size().map_err(e("item size"))?;
    let fmt = if hdr { DirectXPixelFormat::R16G16B16A16Float } else { DirectXPixelFormat::B8G8R8A8UIntNormalized };
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, fmt, 2, size).map_err(e("frame pool"))?;
    let session = pool.CreateCaptureSession(&item).map_err(e("capture session"))?;
    let _ = session.SetIsCursorCaptureEnabled(cursor);
    // 8 Dec 2026: the border goes only for an app that asked for borderless capture first (winutil)
    crate::winutil::borderless_capture_access();
    let _ = session.SetIsBorderRequired(false); // Windows 11 / 10 2104+ - ignored elsewhere
    session.StartCapture().map_err(e("StartCapture"))?;
    let (w, h) = ((size.Width.max(2) as u32) & !1, (size.Height.max(2) as u32) & !1);
    Ok((Source::Win { _item: item, pool, _session: session, d3d, size }, w, h))
}

impl Capture {
    fn new(pool: usize, o: &Opts, log: Log) -> Result<Self, String> {
        unsafe { // SAFETY: D3D11 / DXGI calls on objects made and owned here.
            let sel = pick_output(&o.monitor)?;
            let adesc = sel.adapter.GetDesc1().map_err(e("adapter desc"))?;
            let mut device = None;
            let mut ctx = None;
            D3D11CreateDevice(
                &sel.adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .map_err(e("D3D11CreateDevice"))?;
            let device = device.ok_or("no device")?;
            let ctx = ctx.ok_or("no context")?;
            // Media Foundation uses the device from its own threads.
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            crate::gpuprio::raise(&device, adesc.VendorId, log);

            // frame source: one window if asked (falls back to the monitor), else the monitor
            let mut src = None;
            let (mut width, mut height) = (sel.width, sel.height);
            if o.window != 0 {
                match window_source(&device, o.window, sel.hdr, o.cursor) {
                    Ok((s, w, h)) => {
                        log(&format!("gpu: recording the game window only ({w}x{h})"));
                        src = Some(s);
                        width = w;
                        height = h;
                    }
                    Err(err) => log(&format!("gpu: window capture failed ({err}) - recording the whole monitor")),
                }
            }
            // the whole monitor: Desktop Duplication, or Windows.Graphics.Capture when Windows refuses it
            if src.is_none() {
                if let Err(err) = sel.output.DuplicateOutput(&device) {
                    match monitor_source(&device, &sel.output, sel.hdr, o.cursor) {
                        Ok((s, w, h)) => {
                            log(&format!("gpu: Desktop Duplication refused ({err}) - recording the monitor with Windows Graphics Capture ({w}x{h})"));
                            src = Some(s);
                            width = w;
                            height = h;
                        }
                        Err(err2) => log(&format!("gpu: Desktop Duplication refused ({err}) and Windows Graphics Capture too ({err2})")),
                    }
                }
            }
            let src = match src {
                Some(s) => s,
                None => Source::Dup { output: sel.output.clone(), dup: None },
            };
            // output size: the source size (even), scaled down to the chosen height and to what the encoder takes
            let (out_w, out_h) = crate::outsize::out_size(width, height, o.target_h, &o.codec);

            let bgra = bgra_tex(&device, width, height)?;
            let hdr = if sel.hdr {
                let scale = sdr_scale(&sel.name);
                match HdrConv::new(&device, &bgra, width, height, scale) {
                    Ok(h) => {
                        log(&format!("gpu: HDR monitor - converting to SDR (SDR white {:.0} nits)", 80.0 / scale));
                        Some(h)
                    }
                    Err(err) => {
                        log(&format!("gpu: HDR conversion unavailable ({err}) - colours may look washed out"));
                        None
                    }
                }
            } else {
                None
            };

            let vdev: ID3D11VideoDevice = device.cast().map_err(e("ID3D11VideoDevice"))?;
            let vctx: ID3D11VideoContext = ctx.cast().map_err(e("ID3D11VideoContext"))?;
            let cdesc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: o.fps, Denominator: 1 },
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: DXGI_RATIONAL { Numerator: o.fps, Denominator: 1 },
                OutputWidth: out_w,
                OutputHeight: out_h,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let venum = vdev.CreateVideoProcessorEnumerator(&cdesc).map_err(e("VP enumerator"))?;
            let vproc = vdev.CreateVideoProcessor(&venum, 0).map_err(e("VideoProcessor"))?;
            // Colours: the desktop is full-range sRGB; players expect TV-range (16-235) BT.709 YUV.
            // Without this the processor wrote full-range values into a stream labelled TV-range -> dark, crushed clips.
            if let Ok(vc1) = vctx.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(&vproc, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                vc1.VideoProcessorSetOutputColorSpace1(&vproc, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            } else {
                // bitfield: Usage:1 RGB_Range:1 YCbCr_Matrix:1 YCbCr_xvYCC:1 Nominal_Range:2
                let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 }; // full-range RGB
                let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) }; // BT.709, 16-235
                vctx.VideoProcessorSetStreamColorSpace(&vproc, 0, &input);
                vctx.VideoProcessorSetOutputColorSpace(&vproc, &output);
            }
            // black bars when a window's shape doesn't match the video
            let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { YCbCr: D3D11_VIDEO_COLOR_YCbCrA { Y: 0.0625, Cb: 0.5, Cr: 0.5, A: 1.0 } } };
            vctx.VideoProcessorSetOutputBackgroundColor(&vproc, TRUE, &black);
            let in_v = in_view(&vdev, &venum, &bgra)?;

            let td = D3D11_TEXTURE2D_DESC {
                Width: out_w,
                Height: out_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut nv12 = Vec::new();
            for _ in 0..pool {
                let mut t = None;
                device.CreateTexture2D(&td, None, Some(&mut t)).map_err(e("CreateTexture2D nv12"))?;
                let t = t.ok_or("no nv12 tex")?;
                let mut v = None;
                vdev.CreateVideoProcessorOutputView(&t, &venum, &ovd, Some(&mut v)).map_err(e("VP output view"))?;
                nv12.push((t, v.ok_or("no output view")?));
            }

            let cursor = if o.cursor && matches!(src, Source::Dup { .. }) {
                match CursorDraw::new(&device, &vdev, &venum, width, height) {
                    Ok(c) => Some(c),
                    Err(err) => { log(&format!("gpu: mouse pointer can't be drawn ({err}) - recording without it")); None }
                }
            } else { None };
            let mut c = Capture {
                device, ctx, src, luid: adesc.AdapterLuid, vendor: adesc.VendorId, hdr, width, height, out_w, out_h, bgra,
                vdev, vctx, venum, vproc, in_view: in_v, nv12, cursor, log,
                stale: StaleGuard::new(std::time::Instant::now()), stale_redups: 0, retry_at: std::time::Instant::now(),
                desk_check: std::time::Instant::now(), desk_locked: false, redo_at: None, dup_errors: 0, wait_ms: 0, waited: None, redo_ms: (0.0, 0.0),
            };
            if let Source::Dup { .. } = c.src {
                c.reduplicate();
                if let Source::Dup { dup: None, .. } = c.src {
                    return Err("DuplicateOutput failed".into());
                }
            }
            c.fit();
            Ok(c)
        }
    }

    /// Aspect-correct placement of the input inside the output (black bars if needed).
    fn fit(&self) {
        unsafe { // SAFETY: video processor calls on this struct's own D3D11 objects.
            let (iw, ih, ow, oh) = (self.width as f64, self.height as f64, self.out_w as f64, self.out_h as f64);
            // whole monitor: always fill the picture. A game that switches the screen to a stretched mode
            // (Fortnite / CS2 "stretched res", e.g. 1440x1080 on a 1920x1080 screen) is shown stretched on the
            // monitor, so the clip looks the same. One window: keep its shape (black bars)
            let s = (ow / iw).min(oh / ih);
            if matches!(self.src, Source::Dup { .. }) {
                let dst = RECT { left: 0, top: 0, right: self.out_w as i32, bottom: self.out_h as i32 };
                let src = RECT { left: 0, top: 0, right: self.width as i32, bottom: self.height as i32 };
                self.vctx.VideoProcessorSetStreamSourceRect(&self.vproc, 0, TRUE, Some(&src));
                self.vctx.VideoProcessorSetStreamDestRect(&self.vproc, 0, TRUE, Some(&dst));
                return;
            }
            let (w, h) = (iw * s, ih * s);
            let l = ((ow - w) / 2.0).round() as i32 & !1;
            let t = ((oh - h) / 2.0).round() as i32 & !1;
            let dst = RECT { left: l, top: t, right: (l + w.round() as i32).min(self.out_w as i32), bottom: (t + h.round() as i32).min(self.out_h as i32) };
            let src = RECT { left: 0, top: 0, right: self.width as i32, bottom: self.height as i32 };
            self.vctx.VideoProcessorSetStreamSourceRect(&self.vproc, 0, TRUE, Some(&src));
            self.vctx.VideoProcessorSetStreamDestRect(&self.vproc, 0, TRUE, Some(&dst));
        }
    }

    fn reduplicate(&mut self) {
        let hdr = self.hdr.is_some();
        if let Source::Dup { output, dup } = &mut self.src {
            *dup = unsafe { // SAFETY: DuplicateOutput on this struct's own output and device.
                if hdr {
                    // HDR: ask for half-float frames (scRGB) and tone-map them ourselves
                    output
                        .cast::<IDXGIOutput5>()
                        .ok()
                        .and_then(|o5| o5.DuplicateOutput1(&self.device, 0, &[DXGI_FORMAT_R16G16B16A16_FLOAT]).ok())
                        .or_else(|| output.DuplicateOutput(&self.device).ok())
                } else {
                    output.DuplicateOutput(&self.device).ok()
                }
            };
        }
    }

    /// Whole-monitor capture: the screen mode changed size. New input texture; the pointer overlay is made again
    /// for the new size (it copies the frame), or dropped if that fails.
    fn screen_resized(&mut self, w: u32, h: u32) {
        let (ow, oh) = (self.width, self.height);
        if self.resize_input(w, h).is_err() {
            return;
        }
        if self.cursor.is_some() {
            self.cursor = CursorDraw::new(&self.device, &self.vdev, &self.venum, w, h).ok();
        }
        (self.log)(&format!("gpu: screen is now {w}x{h} (was {ow}x{oh}) - scaled to the recording size"));
    }

    /// The window changed size: new input texture + view (output size stays, the picture is letterboxed).
    fn resize_input(&mut self, w: u32, h: u32) -> Result<(), String> {
        unsafe { // SAFETY: D3D11 calls on this struct's own device.
            let bgra = bgra_tex(&self.device, w, h)?;
            let in_v = in_view(&self.vdev, &self.venum, &bgra)?;
            self.bgra = bgra;
            self.in_view = in_v;
            self.width = w;
            self.height = h;
            self.fit();
            Ok(())
        }
    }

    /// Drop the whole-monitor duplication and make a new one (the old one must be gone first)
    fn redo_dup(&mut self) {
        let t = std::time::Instant::now();
        if let Source::Dup { dup, .. } = &mut self.src {
            *dup = None;
        }
        self.reduplicate();
        let now = std::time::Instant::now();
        let ms = now.duration_since(t).as_secs_f64() * 1000.0;
        self.redo_ms = (ms, self.redo_ms.1.max(ms));
        self.retry_at = now + RETRY_EVERY;
    }

    /// " (took 0.3 ms, slowest 1.0 ms)" for the log lines
    fn redo_took(&self) -> String {
        format!(" (took {:.1} ms, slowest {:.1} ms)", self.redo_ms.0, self.redo_ms.1)
    }

    /// Whole-monitor capture: the newest screen picture into `bgra` if there is one (otherwise keep the last one).
    fn grab_dup(&mut self, hdr: bool) {
        let now = std::time::Instant::now();
        // the lock screen / a UAC prompt: Desktop Duplication can't see it and may stay stuck afterwards. Looked at
        // twice a second; back on the normal desktop = make the capture again at once and once more 2 s later.
        if now.duration_since(self.desk_check) >= std::time::Duration::from_millis(500) {
            self.desk_check = now;
            let normal = input_desktop_normal();
            if !normal && !self.desk_locked {
                self.desk_locked = true;
                (self.log)("gpu: screen locked (or a sign-in / UAC screen) - the clip holds the last picture until it's back");
            } else if normal && self.desk_locked {
                self.desk_locked = false;
                self.redo_dup();
                self.stale.reset(now);
                (self.log)(&format!("gpu: screen unlocked - capture made again{}", self.redo_took()));
                self.redo_at = Some(now + std::time::Duration::from_secs(2));
                return;
            }
        }
        if self.redo_at.is_some_and(|t| now >= t) {
            self.redo_at = None;
            self.redo_dup();
            self.stale.redone(now);
            return;
        }
        let Source::Dup { dup, .. } = &self.src else { return };
        let Some(d) = dup.clone() else {
            // Windows refused the last one: try again a few times a second, not every frame; while locked not at
            // all (the unlock makes it)
            if !self.desk_locked && now >= self.retry_at {
                self.redo_dup();
                self.stale.redone(now);
            }
            return;
        };
        let mut stale = false;
        unsafe { // SAFETY: AcquireNextFrame / ReleaseFrame on this struct's own duplication, each frame released before the next.
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            let t0 = std::time::Instant::now();
            match d.AcquireNextFrame(self.wait_ms, &mut info, &mut res) {
                Ok(()) => {
                    if info.LastPresentTime != 0 {
                        if self.wait_ms > 0 && t0.elapsed() >= Duration::from_micros(200) { self.waited = Some(t0.elapsed()); } // came just before a refresh
                        self.stale.picture(now);
                        if let Some(tex) = res.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                            // the screen changed resolution (a game's own / stretched mode): new input size,
                            // scaled to the recording size (before: only the top-left part was copied)
                            let mut td = D3D11_TEXTURE2D_DESC::default();
                            tex.GetDesc(&mut td);
                            if !hdr && (td.Width != self.width || td.Height != self.height) && td.Width >= 320 && td.Height >= 240 {
                                self.screen_resized(td.Width, td.Height);
                            }
                            self.put(&tex, hdr);
                        }
                    }
                    // the pointer moved / changed shape (only valid until ReleaseFrame)
                    if let Some(cur) = self.cursor.as_mut() {
                        cur.update(&self.device, &d, &info);
                    }
                    let _ = d.ReleaseFrame();
                }
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(err) => {
                    // access lost (resolution change, UAC, lock, fullscreen switch...) - recreate
                    self.dup_errors += 1;
                    drop(d);
                    self.redo_dup();
                    self.stale.redone(now);
                    if matches!(self.dup_errors, 1 | 10 | 100 | 1000) {
                        (self.log)(&format!("gpu: screen capture lost ({:#x}) - made again ({} times){}", err.code().0, self.dup_errors, self.redo_took()));
                    }
                    return;
                }
            }
            // no new picture for a while - also when only the pointer moved (a pointer-only answer kept the old
            // guard from ever running): a still desktop, or a duplication that silently stopped (seen after the
            // lock screen). Making it again costs ~0.3 ms and gives the current screen at once; the wait grows
            // 5 -> 60 s while the screen stays still (StaleGuard)
            if !self.desk_locked && self.stale.due(now) {
                stale = true;
            }
        }
        if stale {
            self.stale_redups += 1;
            let waited = self.stale.wait.as_secs();
            drop(d);
            self.redo_dup();
            self.stale.redone_stale(now);
            if matches!(self.stale_redups, 1 | 10 | 100 | 1000) {
                (self.log)(&format!("gpu: no new screen picture for {waited} s - capture made again ({} times){}", self.stale_redups, self.redo_took()));
            }
        }
    }

    /// Grab the newest frame into `bgra` if there is one (otherwise keep the last one).
    fn grab(&mut self) {
        let hdr = self.hdr.is_some();
        if matches!(self.src, Source::Dup { .. }) {
            self.grab_dup(hdr);
            return;
        }
        // one window (Windows.Graphics.Capture)
        let (frame, resized) = match &mut self.src {
            Source::Win { pool, d3d, size, .. } => {
                let Ok(frame) = pool.TryGetNextFrame() else { return };
                let cs = frame.ContentSize().unwrap_or(*size);
                if cs.Width != size.Width || cs.Height != size.Height {
                    // window resized: recreate the pool at the new size; this frame is skipped
                    *size = cs;
                    let fmt = if hdr { windows::Graphics::DirectX::DirectXPixelFormat::R16G16B16A16Float } else { windows::Graphics::DirectX::DirectXPixelFormat::B8G8R8A8UIntNormalized };
                    let _ = pool.Recreate(&*d3d, fmt, 2, cs);
                    let _ = frame.Close();
                    (None, Some(cs))
                } else {
                    (Some(frame), None)
                }
            }
            _ => return,
        };
        if let Some(cs) = resized {
            let (w, h) = ((cs.Width.max(2) as u32) & !1, (cs.Height.max(2) as u32) & !1);
            if !hdr && (w != self.width || h != self.height) {
                let _ = self.resize_input(w, h);
            }
            return;
        }
        if let Some(frame) = frame {
            unsafe { // SAFETY: WinRT / D3D11 calls on the captured frame, alive for this block.
                let tex = frame
                    .Surface()
                    .ok()
                    .and_then(|s| s.cast::<windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess>().ok())
                    .and_then(|a| a.GetInterface::<ID3D11Texture2D>().ok());
                if let Some(tex) = tex {
                    self.put(&tex, hdr);
                }
            }
            let _ = frame.Close();
        }
    }

    /// Copy a captured texture into `bgra` (through the HDR converter when needed). Sizes may differ (window).
    unsafe fn put(&self, tex: &ID3D11Texture2D, hdr: bool) { // SAFETY: callers pass a texture on this struct's device.
        crate::framecount::NEW_PICS.fetch_add(1, Ordering::Relaxed);
        let mut d = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut d);
        let target: &ID3D11Texture2D = match (&self.hdr, hdr) {
            (Some(h), true) if d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT => &h.fp16,
            _ if d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT => return, // no converter for this frame
            _ => &self.bgra,
        };
        if d.Width == self.width && d.Height == self.height {
            self.ctx.CopyResource(target, tex);
        } else {
            let b = D3D11_BOX { left: 0, top: 0, front: 0, right: d.Width.min(self.width), bottom: d.Height.min(self.height), back: 1 };
            self.ctx.CopySubresourceRegion(target, 0, 0, 0, 0, tex, 0, Some(&b));
        }
        if let (Some(h), true) = (&self.hdr, d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT) {
            h.draw(&self.ctx);
        }
    }

    /// Convert current frame to NV12 into pool slot `i`.
    fn convert(&self, i: usize) -> Result<&ID3D11Texture2D, String> {
        unsafe { // SAFETY: video processor calls on this struct's own views; the pool index is in range (callers use the pool size).
            let (tex, view) = &self.nv12[i];
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: TRUE,
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(match self.cursor.as_ref().filter(|c| c.showing()) {
                    // pointer on screen: frame copy + pointer on top (the clean frame stays for the next tick)
                    Some(c) => { c.draw(&self.ctx, &self.bgra); c.view.clone() }
                    None => self.in_view.clone(),
                })),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let streams = [stream];
            let r = self.vctx.VideoProcessorBlt(&self.vproc, view, 0, &streams);
            let [mut s] = streams;
            ManuallyDrop::drop(&mut s.pInputSurface);
            r.map_err(e("VideoProcessorBlt"))?;
            Ok(tex)
        }
    }
}

// ---- Dark scenes (12 Nov 2026) ----
// The cap itself (when to lower the maximum QP, when to let go) is in darkcap.rs, with its tests.
// Smart bitrate = peak-limited VBR with an average below the ceiling. The AMD encoder keeps that average over a long
// window: busy scenes go above it and calm scenes pay the debt back. Night scenes look "calm" to it, so they fell to
// ~1 Mbps at QP ~22 (FiveM night drive: smeared road, blocky sky) while dark low-contrast detail needs a FINER
// quantizer than bright detail. Fix: ~4x a second, read a few thin stripes of the frame back from the GPU; while most
// of the picture is dark AND the encoder spends less than half its average, lower the encoder's maximum QP one step at
// a time (24 -> 16). Busy dark scenes (city lights) already get their bits and are left alone; bright scenes untouched.
// Offline with the same AMD encoder (day footage, then a dark scene): dark parts +1.3-1.9 dB, ~2-4 instead of ~1-2 Mbps.

const PROBE_STRIPES: u32 = 16;
const PROBE_ROWS: u32 = 8;
/// how often (in frames) the brightness is sampled and the cap revised: ~4x a second at 60 fps
const DARK_EVERY: u64 = 15;

/// Copies 16 thin stripes (8 rows each) of the NV12 frame into a small CPU-readable texture. It is read one sample
/// later (DARK_EVERY frames), so the GPU has long finished and nothing waits.
struct DarkProbe {
    tex: ID3D11Texture2D,
    w: u32,
    h: u32,
    pending: bool,
    last: Option<u32>, // the last share read, used while the card is still busy with the next copy
}

impl DarkProbe {
    unsafe fn new(device: &ID3D11Device, w: u32, h: u32) -> Option<Self> { // SAFETY: callers pass a live device.
        let (w, h) = (w & !1, h & !1);
        if w < 64 || h < PROBE_STRIPES * PROBE_ROWS * 2 {
            return None;
        }
        let td = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: PROBE_STRIPES * PROBE_ROWS,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut t = None;
        device.CreateTexture2D(&td, None, Some(&mut t)).ok()?;
        Some(DarkProbe { tex: t?, w, h, pending: false, last: None })
    }

    unsafe fn sample(&mut self, ctx: &ID3D11DeviceContext, frame: &ID3D11Texture2D) { // SAFETY: callers pass this device's context and a frame texture of the probe's size.
        for s in 0..PROBE_STRIPES {
            let top = ((2 * s + 1) * self.h / (2 * PROBE_STRIPES)) & !1;
            let b = D3D11_BOX { left: 0, top, front: 0, right: self.w, bottom: top + PROBE_ROWS, back: 1 };
            ctx.CopySubresourceRegion(&self.tex, 0, 0, s * PROBE_ROWS, 0, frame, 0, Some(&b));
        }
        self.pending = true;
    }

    /// Dark share (0-100) of the previous sample; None if there is none or it can't be read.
    unsafe fn read(&mut self, ctx: &ID3D11DeviceContext) -> Option<u32> { // SAFETY: callers pass this device's context; the rows read stay inside the mapped staging texture (RowPitch per row).
        if !std::mem::take(&mut self.pending) {
            return None;
        }
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        if let Err(err) = ctx.Map(&self.tex, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut m)) {
            // the card hasn't got to the copy yet (a game keeping it full): never wait here, it held up feeding frames
            self.pending = err.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
            return if self.pending { self.last } else { None };
        }
        let rows: Vec<&[u8]> = (0..(PROBE_STRIPES * PROBE_ROWS) as usize)
            .map(|y| std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), self.w as usize))
            .collect();
        let r = dark_share(&rows);
        ctx.Unmap(&self.tex, 0);
        self.last = r;
        r
    }
}

/// Share (0-100) of 64-pixel cells darker than luma 48 (TV range, ~15 % grey) in PROBE_ROWS-row stripes.
/// None when it reads as all zero: TV-range luma is never below 16, so the copy didn't happen.
fn dark_share(rows: &[&[u8]]) -> Option<u32> {
    let cells_x = rows.first()?.len() / 64;
    let (mut dark, mut cells, mut sum, mut count) = (0u32, 0u32, 0u64, 0u64);
    for stripe in rows.chunks(PROBE_ROWS as usize) {
        for cx in 0..cells_x {
            let (mut s, mut n) = (0u64, 0u64);
            for row in stripe {
                for x in (cx * 64..cx * 64 + 64).step_by(4) {
                    s += row[x] as u64;
                    n += 1;
                }
            }
            dark += (s < 48 * n) as u32;
            cells += 1;
            sum += s;
            count += n;
        }
    }
    if cells == 0 || sum < 8 * count {
        return None;
    }
    Some(dark * 100 / cells)
}

#[cfg(test)]
mod dark_tests {
    use super::*;

    /// Still screen: re-makes at 5, 15, 35, 75, 135, 195 s (waits 5, 10, 20, 40, 60, 60); the picture each fresh
    /// capture hands over doesn't reset the wait, a real change does; unlocking goes back to 5 s.
    #[test]
    fn stale_guard_backs_off_on_a_still_screen() {
        use std::time::Duration as D;
        let t0 = std::time::Instant::now();
        let at = |s: u64| t0 + D::from_secs(s);
        let mut g = StaleGuard::new(t0);
        let mut redos = vec![];
        for s in 0..=200u64 {
            if g.due(at(s)) {
                redos.push(s);
                g.redone_stale(at(s));
                // the fresh capture's first picture comes a moment later
                g.picture(at(s));
            }
        }
        assert_eq!(redos, vec![5, 15, 35, 75, 135, 195]);
        assert_eq!(g.wait, STALE_MAX);
        // the screen really changes: back to 5 s
        g.picture(at(201));
        assert!(!g.due(at(205)) && g.due(at(206)));
        // long still again, then an unlock: 5 s again
        g.redone_stale(at(206));
        g.redone_stale(at(216));
        assert_eq!(g.wait, D::from_secs(20));
        g.reset(at(220));
        assert!(g.due(at(225)));
        // a game drawing every frame never makes it due
        let mut g = StaleGuard::new(t0);
        for ms in (0..60_000u64).step_by(16) {
            let now = t0 + D::from_millis(ms);
            assert!(!g.due(now));
            g.picture(now);
        }
    }

    /// What the stuck-picture guard's "make the capture again" costs on this PC (24 Nov 2026), and the lock check.
    /// cargo test -p echo-core --release --lib redup_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn redup_cost() {
        unsafe { // SAFETY: a test on the real device; every object is made here.
            let sel = pick_output("").unwrap();
            let mut device = None;
            D3D11CreateDevice(&sel.adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut device), None, None).unwrap();
            let device = device.unwrap();
            let (mut dup_ms, mut first_ms, mut worst) = (0.0f64, 0.0f64, 0.0f64);
            let n = 30;
            for _ in 0..n {
                let t0 = std::time::Instant::now();
                let d = sel.output.DuplicateOutput(&device).unwrap();
                let t1 = std::time::Instant::now();
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut res: Option<IDXGIResource> = None;
                if d.AcquireNextFrame(200, &mut info, &mut res).is_ok() {
                    let _ = d.ReleaseFrame();
                }
                let t2 = std::time::Instant::now();
                drop(d);
                let a = (t1 - t0).as_secs_f64() * 1000.0;
                dup_ms += a;
                first_ms += (t2 - t1).as_secs_f64() * 1000.0;
                worst = worst.max(a);
            }
            let t = std::time::Instant::now();
            for _ in 0..1000 {
                let _ = input_desktop_normal();
            }
            let desk_us = t.elapsed().as_secs_f64() * 1000.0;
            println!(
                "{}x{}: DuplicateOutput {:.2} ms average ({:.2} worst), first picture after it {:.2} ms, lock check {:.1} us",
                sel.width, sel.height, dup_ms / n as f64, worst, first_ms / n as f64, desk_us
            );
        }
    }




    #[test]
    fn dark_share_counts_dark_cells_and_rejects_zeros() {
        let dark = vec![20u8; 128];
        let bright = vec![120u8; 128];
        let rows: Vec<&[u8]> = (0..PROBE_ROWS).map(|_| &dark[..]).chain((0..PROBE_ROWS).map(|_| &bright[..])).collect();
        assert_eq!(dark_share(&rows), Some(50));
        let zeros = vec![0u8; 128];
        let z: Vec<&[u8]> = (0..PROBE_ROWS).map(|_| &zeros[..]).collect();
        assert_eq!(dark_share(&z), None);
    }
}

/// Encoder output of the last 4 x DARK_EVERY frames, as bits per second.
struct RateWin {
    buckets: [u64; 4],
    i: usize,
}

impl RateWin {
    fn add(&mut self, bytes: usize) {
        self.buckets[self.i] += bytes as u64;
    }
    /// close the current bucket; returns the rate over the window
    fn roll(&mut self, fps: u32) -> u64 {
        let total: u64 = self.buckets.iter().sum();
        self.i = (self.i + 1) % self.buckets.len();
        self.buckets[self.i] = 0;
        total * 8 * fps as u64 / (self.buckets.len() as u64 * DARK_EVERY)
    }
}

/// Where the encoder's NV12 frames come from: the screen (Capture), or decoded test frames (encode_test).
trait FrameSrc {
    fn device(&self) -> &ID3D11Device;
    fn ctx(&self) -> &ID3D11DeviceContext;
    fn luid(&self) -> LUID;
    fn vendor(&self) -> u32;
    fn out_w(&self) -> u32;
    fn out_h(&self) -> u32;
    /// take the newest frame
    fn grab(&mut self);
    fn grab_waiting(&mut self, _ms: u32) -> Option<Duration> { self.grab(); None } // may wait _ms for a refresh: how long it did
    /// that frame as NV12 in pool slot `i`
    fn convert(&self, i: usize) -> Result<&ID3D11Texture2D, String>;
}

impl FrameSrc for Capture {
    fn device(&self) -> &ID3D11Device { &self.device }
    fn ctx(&self) -> &ID3D11DeviceContext { &self.ctx }
    fn luid(&self) -> LUID { self.luid }
    fn vendor(&self) -> u32 { self.vendor }
    fn out_w(&self) -> u32 { self.out_w }
    fn out_h(&self) -> u32 { self.out_h }
    fn grab(&mut self) { Capture::grab(self) }
    fn grab_waiting(&mut self, ms: u32) -> Option<Duration> { (self.wait_ms, self.waited) = (ms, None); Capture::grab(self); self.wait_ms = 0; self.waited.take() }
    fn convert(&self, i: usize) -> Result<&ID3D11Texture2D, String> { Capture::convert(self, i) }
}

/// Test hook: the encoder "refuses" every max QP below 51 (the dark-scene boost must switch itself off)
#[doc(hidden)]
pub static TEST_REFUSE_MAX_QP: AtomicBool = AtomicBool::new(false);

struct Encoder {
    mft: IMFTransform,
    api: Option<ICodecAPI>,
    events: IMFMediaEventGenerator,
    _mgr: IMFDXGIDeviceManager,
    /// the average bitrate it aims for (bits/s)
    mean_bps: u32,
    /// the encoder takes a maximum QP (CODECAPI_AVEncVideoMaxQP) - the dark-scene cap needs it
    max_qp: bool,
}

unsafe fn set_codec(api: &ICodecAPI, key: &GUID, v: u32) { // SAFETY: callers pass the encoder's own ICodecAPI.
    let _ = api.SetValue(key, &VARIANT::from(v));
}

/// A recording's own rate control (Settings > Quality > Recording). Returns the average bitrate to put in the output
/// type, or None when the encoder refused the mode (the caller then sets up CBR / smart bitrate as usual).
unsafe fn set_own_rc(api: &ICodecAPI, rc: &crate::settings::RateCtl, log: impl Fn(&str)) -> Option<u32> { // SAFETY: callers pass the encoder's own ICodecAPI.
    let bps = rc.kbps.saturating_mul(1000);
    let ok = match rc.mode.as_str() {
        "cbr" => {
            let ok = try_rate_mode(api, eAVEncCommonRateControlMode_CBR);
            set_codec(api, &CODECAPI_AVEncCommonMeanBitRate, bps);
            ok.then(|| format!("CBR {} kbps", rc.kbps))
        }
        "vbr" => {
            let max = rc.max_kbps.saturating_mul(1000);
            let ok = try_rate_mode(api, eAVEncCommonRateControlMode_PeakConstrainedVBR);
            set_codec(api, &CODECAPI_AVEncCommonMeanBitRate, bps);
            set_codec(api, &CODECAPI_AVEncCommonMaxBitRate, max);
            ok.then(|| format!("VBR average {} kbps, max {} kbps", rc.kbps, rc.max_kbps))
        }
        "cqp" => {
            // CODECAPI_AVEncVideoEncodeQP is a UINT64 of 16-bit QPs (default / I / P / B by driver): the same in all four
            let q = rc.qp.min(51) as u64;
            let ok = try_rate_mode(api, eAVEncCommonRateControlMode_Quality)
                && api.SetValue(&CODECAPI_AVEncVideoEncodeQP, &VARIANT::from(q | q << 16 | q << 32 | q << 48)).is_ok();
            ok.then(|| format!("CQP {}", rc.qp))
        }
        "cq" => {
            let ok = try_rate_mode(api, eAVEncCommonRateControlMode_Quality)
                && api.SetValue(&CODECAPI_AVEncCommonQuality, &VARIANT::from(rc.cq.clamp(1, 100))).is_ok();
            ok.then(|| format!("quality {}", rc.cq))
        }
        _ => None,
    };
    match ok {
        Some(m) => {
            log(&format!("gpu: rate control {m} (Recording settings)"));
            Some(bps)
        }
        None => {
            log(&format!("gpu: this encoder refused rate control '{}' - using the usual one", rc.mode));
            None
        }
    }
}

/// Set a rate control mode and read it back: some encoders accept the call but keep their old mode.
unsafe fn try_rate_mode(api: &ICodecAPI, m: eAVEncCommonRateControlMode) -> bool { // SAFETY: callers pass the encoder's own ICodecAPI.
    api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &VARIANT::from(m.0 as u32)).is_ok()
        && api.GetValue(&CODECAPI_AVEncCommonRateControlMode).ok().and_then(|v| u32::try_from(&v).ok()) == Some(m.0 as u32)
}

impl Encoder {
    fn new(cap: &impl FrameSrc, fps: u32, bitrate: u32, gop: u32, codec: &str, smart: bool, quality: u32, rc: &crate::settings::RateCtl, log: Log) -> Result<Self, String> {
        unsafe { // SAFETY: Media Foundation calls on objects made and owned here.
            let (subtype, cname) = match codec {
                "hevc" => (MFVideoFormat_HEVC, "HEVC"),
                "av1" => (MFVideoFormat_AV1, "AV1"),
                _ => (MFVideoFormat_H264, "H.264"),
            };
            let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
            let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            // 1) the encoder on the same GPU as the capture (needed with two GPUs, e.g. NVIDIA + Intel/AMD)
            let luid = [cap.luid().LowPart.to_le_bytes(), (cap.luid().HighPart as u32).to_le_bytes()].concat();
            let mut attrs = None;
            if MFCreateAttributes(&mut attrs, 1).is_ok() {
                if let Some(a) = &attrs {
                    if a.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid).is_ok() {
                        let _ = MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                            None, Some(&out_info), a, &mut acts, &mut count);
                    }
                }
            }
            // 2) any hardware encoder (older Windows)
            if count == 0 || acts.is_null() {
                count = 0;
                MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, None, Some(&out_info), &mut acts, &mut count)
                    .map_err(e("MFTEnumEx"))?;
            }
            if count == 0 || acts.is_null() {
                return Err(format!("No hardware {cname} encoder (MFT) found on this GPU"));
            }
            let list = std::slice::from_raw_parts_mut(acts, count as usize);
            // prefer the capture GPU's vendor (VEN_1002 AMD, VEN_10DE NVIDIA, VEN_8086 Intel), else the first
            let want = format!("VEN_{:04X}", cap.vendor());
            let vendor_of = |a: &IMFActivate| {
                let mut buf = [0u16; 64];
                let mut n = 0u32;
                let _ = a.GetString(&MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, &mut buf, Some(&mut n));
                String::from_utf16_lossy(&buf[..n as usize])
            };
            let idx = list.iter().position(|a| a.as_ref().map_or(false, |a| vendor_of(a).eq_ignore_ascii_case(&want))).unwrap_or(0);
            // 18 Nov 2026: the preferred encoder first, then the others on the list - a user's Intel Quick Sync MFT failed
            // with "ActivateObject: Unspecified error" and Echo gave up on zero-copy without trying anything else
            let mut order: Vec<usize> = vec![idx];
            order.extend((0..list.len()).filter(|&i| i != idx));
            let mut picked: Option<IMFTransform> = None;
            let mut last_err = String::new();
            for i in order {
                let Some(act) = list[i].clone() else { continue };
                let mut name_buf = [0u16; 256];
                let mut name_len = 0u32;
                let _ = act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name_buf, Some(&mut name_len));
                let ename = String::from_utf16_lossy(&name_buf[..(name_len as usize).min(name_buf.len())]);
                log(&format!("gpu: {cname} encoder '{ename}' ({})", vendor_of(&act)));
                match act.ActivateObject::<IMFTransform>() {
                    Ok(m) => {
                        if let Ok(mut n) = ENCODER_NAME.lock() {
                            *n = ename.trim().to_string();
                        }
                        picked = Some(m);
                        break;
                    }
                    Err(x) => {
                        last_err = format!("ActivateObject: {x}");
                        log(&format!("gpu: encoder '{}' didn't start ({last_err}) - trying the next one", ename.trim()));
                    }
                }
            }
            // free the list either way (it leaked when the encoder didn't start)
            for a in list.iter_mut() {
                drop(a.take());
            }
            CoTaskMemFree(Some(acts as *const _));
            let mft = picked.ok_or(if last_err.is_empty() { "null activate".to_string() } else { last_err })?;

            let attrs = mft.GetAttributes().map_err(e("GetAttributes"))?;
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(e("ASYNC_UNLOCK"))?;
            // one frame at a time, unless that couldn't keep up here (encqueue.rs)
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, crate::encqueue::low_latency(&ENCODER_NAME.lock().map(|n| n.clone()).unwrap_or_default(), cap.out_w(), cap.out_h(), fps) as u32);

            let mut token = 0u32;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr).map_err(e("DXGIDeviceManager"))?;
            let mgr = mgr.ok_or("no device manager")?;
            mgr.ResetDevice(cap.device(), token).map_err(e("ResetDevice"))?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                .map_err(e("SET_D3D_MANAGER"))?;

            let api = mft.cast::<ICodecAPI>().ok();
            // average the encoder aims for: the full bitrate for CBR, lower for smart bitrate (some encoders, e.g. AMD,
            // take their target from the output type's MF_MT_AVG_BITRATE rather than from ICodecAPI)
            let mut avg_target = bitrate;
            // the recording's own mode (29 Nov 2026): set, read back, CBR when the driver refuses it
            let own = if let (Some(api), false) = (&api, rc.mode.is_empty()) { set_own_rc(api, rc, log) } else { None };
            if let Some(t) = own {
                avg_target = t;
                set_codec(api.as_ref().unwrap(), &CODECAPI_AVEncMPVGOPSize, gop);
                set_codec(api.as_ref().unwrap(), &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            } else if let Some(api) = &api {
                // Smart bitrate: peak-limited VBR. The bitrate setting is a hard ceiling (never bigger than the old CBR clips);
                // the average target follows the quality level (72 -> 60%, 82 -> 75%, 90 -> 90%), and calm moments fall far
                // below it. (MF "Quality" mode was tried: AMD ignored MaxBitRate there - 88 Mbps at a 12 Mbps cap.)
                let pct = if quality <= 72 { 60 } else if quality <= 82 { 75 } else { 90 };
                let mean = bitrate / 100 * pct;
                let vbr = smart && try_rate_mode(api, eAVEncCommonRateControlMode_PeakConstrainedVBR);
                if vbr { avg_target = mean; }
                let mode = if vbr {
                    set_codec(&api, &CODECAPI_AVEncCommonMeanBitRate, mean);
                    set_codec(&api, &CODECAPI_AVEncCommonMaxBitRate, bitrate);
                    format!("peak-limited VBR, average {pct}%")
                } else {
                    set_codec(&api, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
                    set_codec(&api, &CODECAPI_AVEncCommonMeanBitRate, bitrate);
                    if smart { "CBR (smart bitrate not supported by this encoder)".to_string() } else { "CBR".to_string() }
                };
                log(&format!("gpu: rate control {mode}, max {} Mbps", bitrate / 1_000_000));
                set_codec(&api, &CODECAPI_AVEncMPVGOPSize, gop);
                set_codec(&api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            }

            let size = ((cap.out_w() as u64) << 32) | cap.out_h() as u64;
            let rate = ((fps as u64) << 32) | 1;
            let ot = MFCreateMediaType().map_err(e("MFCreateMediaType"))?;
            ot.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(e("out major"))?;
            ot.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(e("out subtype"))?;
            ot.SetUINT32(&MF_MT_AVG_BITRATE, avg_target).map_err(e("out bitrate"))?;
            ot.SetUINT64(&MF_MT_FRAME_SIZE, size).map_err(e("out size"))?;
            ot.SetUINT64(&MF_MT_FRAME_RATE, rate).map_err(e("out rate"))?;
            ot.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1).map_err(e("out par"))?;
            ot.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(e("out il"))?;
            let _ = ot.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            let _ = ot.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = ot.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = ot.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            match codec {
                "hevc" => { let _ = ot.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32); }
                "av1" => {}
                _ => ot.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32).map_err(e("out profile"))?,
            }
            mft.SetOutputType(0, &ot, 0).map_err(e("SetOutputType"))?;
            // setting the output type can reset rate control on some drivers: apply it again
            if let (Some(api), true) = (&api, own.is_some()) {
                let _ = set_own_rc(api, rc, |_| {});
            } else if let (Some(api), true) = (&api, avg_target != bitrate) {
                if try_rate_mode(api, eAVEncCommonRateControlMode_PeakConstrainedVBR) {
                    set_codec(&api, &CODECAPI_AVEncCommonMeanBitRate, avg_target);
                    set_codec(&api, &CODECAPI_AVEncCommonMaxBitRate, bitrate);
                }
                let got = api.GetValue(&CODECAPI_AVEncCommonMeanBitRate).ok().and_then(|v| u32::try_from(&v).ok()).unwrap_or(0);
                log(&format!("gpu: average bitrate after setup {:.1} Mbps", got as f64 / 1e6));
            }

            let it = MFCreateMediaType().map_err(e("MFCreateMediaType"))?;
            it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(e("in major"))?;
            it.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(e("in subtype"))?;
            it.SetUINT64(&MF_MT_FRAME_SIZE, size).map_err(e("in size"))?;
            it.SetUINT64(&MF_MT_FRAME_RATE, rate).map_err(e("in rate"))?;
            it.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1).map_err(e("in par"))?;
            it.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(e("in il"))?;
            let _ = it.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            let _ = it.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = it.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = it.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            mft.SetInputType(0, &it, 0).map_err(e("SetInputType"))?;

            let events: IMFMediaEventGenerator = mft.cast().map_err(e("event generator"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(e("BEGIN_STREAMING"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(e("START_OF_STREAM"))?;
            // (the dark-scene cap changes the max QP: not with a recording's own rate control)
            let max_qp = own.is_none() && api.as_ref().map_or(false, |a| a.IsSupported(&CODECAPI_AVEncVideoMaxQP).is_ok());
            Ok(Encoder { mft, api, events, _mgr: mgr, mean_bps: avg_target, max_qp })
        }
    }

    /// Change the maximum QP while encoding (dark scenes); false if the encoder refused it.
    fn set_max_qp(&self, qp: u32) -> bool {
        if qp != 51 && TEST_REFUSE_MAX_QP.load(Ordering::Relaxed) {
            return false;
        }
        self.api.as_ref().map_or(false, |a| unsafe { a.SetValue(&CODECAPI_AVEncVideoMaxQP, &VARIANT::from(qp)).is_ok() }) // SAFETY: SetValue on the encoder's own ICodecAPI.
    }

    /// Ask for an IDR frame (segments can only be cut on keyframes).
    fn force_key(&self) {
        if let Some(api) = &self.api {
            unsafe { set_codec(api, &CODECAPI_AVEncVideoForceKeyFrame, 1) }; // SAFETY: the encoder's own ICodecAPI.
        }
    }

    fn feed(&self, tex: &ID3D11Texture2D, time: i64, dur: i64) -> Result<(), String> {
        unsafe { // SAFETY: Media Foundation calls with a texture on the encoder's device.
            let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)
                .map_err(e("DXGISurfaceBuffer"))?;
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                if let Ok(len) = b2.GetContiguousLength() {
                    let _ = buf.SetCurrentLength(len);
                }
            }
            let sample = MFCreateSample().map_err(e("MFCreateSample"))?;
            sample.AddBuffer(&buf).map_err(e("AddBuffer"))?;
            sample.SetSampleTime(time).map_err(e("SetSampleTime"))?;
            sample.SetSampleDuration(dur).map_err(e("SetSampleDuration"))?;
            self.mft.ProcessInput(0, &sample, 0).map_err(e("ProcessInput"))
        }
    }

    /// Pull one encoded frame (Annex B H.264 / HEVC, or AV1 OBUs).
    /// the frame's bytes into `out`; Ok(its sample time, when the encoder gave one back)
    fn drain(&self, out: &mut Vec<u8>) -> Result<Option<i64>, String> {
        unsafe { // SAFETY: ProcessOutput on the encoder's own transform; the sample and events it hands back are taken once.
            let mut bufs = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0u32;
            let r = self.mft.ProcessOutput(0, &mut bufs, &mut status);
            let sample = ManuallyDrop::take(&mut bufs[0].pSample);
            let _events = ManuallyDrop::take(&mut bufs[0].pEvents);
            if let Err(err) = r {
                if err.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    let t = self.mft.GetOutputAvailableType(0, 0).map_err(e("GetOutputAvailableType"))?;
                    self.mft.SetOutputType(0, &t, 0).map_err(e("SetOutputType (change)"))?;
                    return Ok(None);
                }
                return Err(format!("ProcessOutput: {err}"));
            }
            let Some(sample) = sample else { return Ok(None) };
            let buf = sample.ConvertToContiguousBuffer().map_err(e("ContiguousBuffer"))?;
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut p, None, Some(&mut len)).map_err(e("Lock"))?;
            out.extend_from_slice(std::slice::from_raw_parts(p, len as usize));
            let _ = buf.Unlock();
            Ok(sample.GetSampleTime().ok())
        }
    }
}

fn write_all(pipe: HANDLE, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let mut n = 0u32;
        if unsafe { WriteFile(pipe, Some(data), Some(&mut n), None) }.is_err() || n == 0 { // SAFETY: WriteFile on the pipe this thread owns, with a slice that outlives the call.
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

/// Runs until `stop` is set or ffmpeg goes away. Call on its own thread.
pub fn run(pipe: Pipe, stop: Arc<AtomicBool>, o: Opts, log: Log) {
    let pipe = HANDLE(pipe.0 as _);
    // 21 Nov 2026: this thread = capture + encoder feeding, kept apart in the performance numbers (recorder.rs PERF_TIDS)
    crate::recorder::PERF_TIDS[0].store(crate::recorder::os_thread_id(), Ordering::Relaxed);
    let res = (|| -> Result<(), String> {
        unsafe { // SAFETY: COM / Media Foundation start-up on this thread.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(e("MFStartup"))?;
        }
        let pool = 8;
        let mut cap = Capture::new(pool, &o, log)?;
        log(&format!("gpu: capturing {}x{} -> {}x{} @{}fps (zero-copy)", cap.width, cap.height, cap.out_w, cap.out_h, o.fps));
        encode(&mut cap, pool, pipe, &stop, &o, log)
    })();
    if let Err(err) = res {
        log(&format!("gpu: failed: {err}"));
    }
    unsafe { // SAFETY: the pipe handle is ours and closed once, here.
        let _ = CloseHandle(pipe);
    }
}

/// The encoder loop: frames from `cap` -> hardware encoder -> `pipe`, paced to real time, until `stop` or the reader
/// (ffmpeg) goes away.
fn encode(cap: &mut impl FrameSrc, pool: usize, pipe: HANDLE, stop: &AtomicBool, o: &Opts, log: Log) -> Result<(), String> {
    let fps = o.fps;
    let gop = o.gop;
    let mut enc = Encoder::new(cap, fps, o.bitrate_mbps * 1_000_000, gop, &o.codec, o.smart_bitrate, o.smart_quality, &o.rc, log)?;
    // dark scenes get a lower max QP while the encoder starves them (see DarkProbe)
    let mut probe = if enc.max_qp { unsafe { DarkProbe::new(cap.device(), cap.out_w(), cap.out_h()) } } else { None }; // SAFETY: the capture's own device.
    if probe.is_none() {
        log(if enc.max_qp { "gpu: dark-scene boost off (no frame probe)" } else { "gpu: dark-scene boost off (encoder has no max QP)" });
    }
    let mut dark = DarkCap::new(enc.mean_bps, o.bitrate_mbps * 1_000_000, o.smart_quality);
    let mut q = crate::encqueue::Queue::new(fps, log); // does the encoder keep up one frame at a time?
    let mut win = RateWin { buckets: [0; 4], i: 0 };
    let (mut dark_logs, mut unread) = (0u32, 0u32);
    // what the dark-scene checks cost (CPU time on this thread), logged when recording stops
    let (mut checks, mut check_time) = (0u32, Duration::ZERO);

    unsafe { // SAFETY: ConnectNamedPipe on the pipe this thread owns.
        if let Err(err) = ConnectNamedPipe(pipe, None) {
            if err.code() != ERROR_PIPE_CONNECTED.to_hresult() {
                return Err(format!("ConnectNamedPipe: {err}"));
            }
        }
    }
    log("gpu: ffmpeg connected, encoding");
    VIDEO_WROTE_AT.store(crate::recorder::now_ms(), Ordering::Relaxed);
    let mut fp = crate::framepipe::FramePipe::new(o.timed, &o.codec, cap.out_w(), cap.out_h());
    if !fp.start(|b| write_all(pipe, b)) { return Ok(()); }
    crate::encwatch::start(log);

    let frame = Duration::from_secs_f64(1.0 / fps as f64);
    let dur = 10_000_000i64 / fps as i64;
    let mut start = Instant::now();
    let mut n: u64 = 0;
    let mut behind: u64 = 0;
    let mut rep = crate::framecount::Report::new(start); // + the step times (encsteps.rs), from zero
    crate::encsteps::reset();
    let mut vlock = crate::vsynclock::VsyncLock::default(); // looks between the monitor's refreshes: none missed or repeated
    let mut out = Vec::with_capacity(1 << 20);
    let mut sent: u64 = 0;
    while !stop.load(Ordering::Relaxed) {
        let ev = crate::encsteps::time(Step::Wait, || unsafe { enc.events.GetEvent(MF_EVENT_FLAG_NONE) }).map_err(e("GetEvent"))?; // SAFETY: GetEvent on the encoder's own event queue.
        let kind = unsafe { ev.GetType() }.map_err(e("GetType"))?; // SAFETY: an event the queue just handed out.
        crate::encwatch::event(kind, unsafe { ev.GetStatus() }.map(|h| h.0).unwrap_or(0)); // SAFETY: an event the queue just handed out.
        if kind == METransformNeedInput.0 as u32 {
            // pace to real time
            let due = start + frame * n as u32 + vlock.shift;
            let now = Instant::now();
            let late = due <= now;
            if due > now {
                std::thread::sleep(due - now);
            } else if now - due > frame * 2 {
                LATE.fetch_add(1, Ordering::Relaxed);
            }
            // more than 2 frames behind, and further than at the last frame: that many were lost (the first second is
            // the encoder starting up)
            let lag = (now.saturating_duration_since(due).as_secs_f64() * fps as f64) as u64;
            let lag = if lag > 2 { lag } else { 0 };
            if n > fps as u64 {
                LOST.fetch_add(lag.saturating_sub(behind), Ordering::Relaxed);
            }
            // the frames it missed are left out, not sent in a burst once the card is free (pace.rs, 13 Dec 2026)
            let skip = crate::pace::skip(lag, fps, o.timed);
            start += frame * skip as u32;
            behind = lag - skip;
            FRAMES.fetch_add(1, Ordering::Relaxed);
            rep.tick(n, now, log); // once a minute: fed / new screen pictures / encoded
            let (pics, waited) = (crate::framecount::NEW_PICS.load(Ordering::Relaxed), crate::encsteps::time(Step::Grab, || cap.grab_waiting(vlock.wait_ms())));
            vlock.after(crate::framecount::NEW_PICS.load(Ordering::Relaxed) != pics, waited, frame);
            let taken = fp.sample(n as i64 * dur); // when the picture was taken (framepipe.rs)
            let c = &*cap;
            let tex = crate::encsteps::time(Step::Convert, move || c.convert((n as usize) % pool))?;
            if n % DARK_EVERY == 0 {
                let mut off = None;
                if let Some(p) = probe.as_mut() {
                    let t0 = Instant::now();
                    let share = unsafe { p.read(cap.ctx()) }; // SAFETY: the capture's own context.
                    unsafe { p.sample(cap.ctx(), tex) }; // SAFETY: the capture's own context and a texture of its output size.
                    let rate = win.roll(fps);
                    // a driver that can't copy parts of an NV12 frame reads as all zero: stop after 2 s of that
                    unread = if share.is_some() || n == 0 { 0 } else { unread + 1 };
                    if unread >= 8 {
                        off = Some("frames can't be read back".to_string());
                    }
                    if let Some(q) = dark.step(share, rate) {
                        let ok = enc.set_max_qp(q);
                        if !ok {
                            off = Some(format!("encoder refused max QP {q}"));
                        } else if dark_logs < 20 && (q == 24 || q == 51) {
                            // the start and end of a dark stretch (the steps in between would fill the log)
                            dark_logs += 1;
                            log(&format!("gpu: dark scene {}%, {:.1} Mbps -> max QP {q}", share.unwrap_or(0), rate as f64 / 1e6));
                        }
                    }
                    checks += 1;
                    check_time += t0.elapsed();
                }
                if let Some(why) = off {
                    log(&format!("gpu: dark-scene boost off ({why})"));
                    let _ = enc.set_max_qp(51);
                    probe = None;
                }
            }
            if n % gop as u64 == 0 {
                enc.force_key();
            }
            crate::encsteps::time(Step::Feed, || enc.feed(tex, taken, dur))?;
            crate::encwatch::fed(); crate::encsteps::fed();
            n += 1;
            if q.fed(late, Instant::now(), log) {
                if let Some(new) = q.remake(log, || Encoder::new(&*cap, fps, o.bitrate_mbps * 1_000_000, gop, &o.codec, o.smart_bitrate, o.smart_quality, &o.rc, log)) { enc = new; dark = DarkCap::new(enc.mean_bps, o.bitrate_mbps * 1_000_000, o.smart_quality); start = Instant::now() - frame * n as u32; } // the clock starts here: no burst to catch up the frames it fell behind
            }
        } else if kind == METransformHaveOutput.0 as u32 {
            out.clear();
            let time = crate::encsteps::time(Step::Drain, || enc.drain(&mut out))?;
            win.add(out.len());
            crate::framecount::encoded(&out);
            crate::encwatch::output(out.len()); if !out.is_empty() { crate::encsteps::out(); }
            if sent == 0 && !out.is_empty() && o.codec != "av1" {
                // ffmpeg needs the SPS first; when it quits at once this line says whether the encoder sent it
                log(&format!("gpu: first packet {} bytes, NAL types {:?}", out.len(), crate::failtext::nal_types(&out, o.codec == "hevc", 6)));
            }
            if sent == 0 && !out.is_empty() {
                // the sound counts from this moment (ffmpeg starts the picture's clock here)
                crate::recorder::FIRST_PICTURE.lock().unwrap().get_or_insert_with(Instant::now);
            }
            if !out.is_empty() {
                if !crate::encsteps::time(Step::Write, || fp.packet(time, &out, log, |b| write_all(pipe, b))) {
                    if !stop.load(Ordering::Relaxed) { log(&format!("gpu: ffmpeg stopped reading after {n} frames ({} KB sent)", sent / 1024)); }
                    break; // ffmpeg exited
                }
                VIDEO_WROTE_AT.store(crate::recorder::now_ms(), Ordering::Relaxed);
            }
            sent += out.len() as u64;
        }
    }
    if checks > 0 {
        log(&format!("gpu: {n} frames; dark-scene checks: {checks}, {:.0} us each (CPU)",
            check_time.as_secs_f64() * 1e6 / checks as f64));
    }
    Ok(())
}

/// Brings finished NV12 frames back from the graphics card, for the encoders that run in ffmpeg. A frame is read one
/// frame later than it was copied: by then the card is done with it and nothing waits.
struct ReadBack {
    ring: [ID3D11Texture2D; 2],
    w: usize,
    h: usize,
    /// frames copied so far
    n: usize,
    buf: Vec<u8>,
}

impl ReadBack {
    unsafe fn new(device: &ID3D11Device, w: u32, h: u32) -> Result<Self, String> { // SAFETY: callers pass a live device.
        let td = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let one = || -> Result<ID3D11Texture2D, String> {
            let mut t = None;
            device.CreateTexture2D(&td, None, Some(&mut t)).map_err(e("CreateTexture2D read back"))?;
            t.ok_or_else(|| "no read back texture".to_string())
        };
        let (w, h) = (w as usize, h as usize);
        Ok(ReadBack { ring: [one()?, one()?], w, h, n: 0, buf: vec![0; w * h * 3 / 2] })
    }

    unsafe fn push(&mut self, ctx: &ID3D11DeviceContext, frame: &ID3D11Texture2D) { // SAFETY: callers pass this device's context and a frame of the ring's size.
        ctx.CopyResource(&self.ring[self.n % 2], frame);
        self.n += 1;
    }

    /// The frame before the newest one (the newest itself while there is only one).
    unsafe fn pull(&mut self, ctx: &ID3D11DeviceContext) -> Result<&[u8], String> { // SAFETY: callers pass this device's context; each row copied stays inside the mapped texture and self.buf.
        let tex = &self.ring[if self.n < 2 { 0 } else { self.n % 2 }];
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(tex, 0, D3D11_MAP_READ, 0, Some(&mut m)).map_err(e("Map read back"))?;
        // the colour rows come right after the brightness rows
        for (y, row) in self.buf.chunks_exact_mut(self.w).take(self.h * 3 / 2).enumerate() {
            std::ptr::copy_nonoverlapping((m.pData as *const u8).add(y * m.RowPitch as usize), row.as_mut_ptr(), self.w);
        }
        ctx.Unmap(tex, 0);
        Ok(&self.buf)
    }
}

/// The backup when no encoder takes frames on the graphics card: same capture (HDR, game window, pointer), the card
/// still shrinks and converts the picture, and only that small NV12 picture goes through memory into `pipe`, for an
/// encoder in ffmpeg. `size` gets the picture's size once a first frame really came back, or why not.
pub fn run_raw(pipe: Pipe, stop: Arc<AtomicBool>, o: Opts, size: std::sync::mpsc::Sender<Result<(u32, u32), String>>, log: Log) {
    let pipe = HANDLE(pipe.0 as _);
    crate::recorder::PERF_TIDS[0].store(crate::recorder::os_thread_id(), Ordering::Relaxed);
    let res = (|| -> Result<(), String> {
        unsafe { // SAFETY: COM start-up on this thread.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut cap = Capture::new(2, &o, log)?;
        let ctx = cap.ctx.clone();
        let mut back = unsafe { ReadBack::new(&cap.device, cap.out_w, cap.out_h)? }; // SAFETY: the capture's own device.
        cap.grab();
        let first = unsafe { // SAFETY: the capture's own context and textures.
            let tex = cap.convert(0)?;
            back.push(&ctx, tex);
            back.pull(&ctx)?
        };
        // even a black picture is 16, not 0: some drivers hand back nothing at all
        if first[..cap.out_w as usize * cap.out_h as usize].iter().all(|&b| b == 0) {
            return Err("frames can't be read back on this graphics driver".into());
        }
        log(&format!("gpu: capturing {}x{} -> {}x{} @{}fps (read back for ffmpeg's encoder)", cap.width, cap.height, cap.out_w, cap.out_h, o.fps));
        // nobody waits any more: another way is in use already
        if size.send(Ok((cap.out_w, cap.out_h))).is_err() {
            return Err("started too late".into());
        }
        raw_frames(&mut cap, &ctx, &mut back, pipe, &stop, o.fps)
    })();
    if let Err(err) = res {
        log(&format!("gpu: read back failed: {err}"));
        let _ = size.send(Err(err));
    }
    unsafe { // SAFETY: the pipe handle is ours and closed once, here.
        let _ = CloseHandle(pipe);
    }
}

fn raw_frames(cap: &mut Capture, ctx: &ID3D11DeviceContext, back: &mut ReadBack, pipe: HANDLE, stop: &AtomicBool, fps: u32) -> Result<(), String> {
    unsafe { // SAFETY: ConnectNamedPipe on the pipe this thread owns.
        if let Err(err) = ConnectNamedPipe(pipe, None) {
            if err.code() != ERROR_PIPE_CONNECTED.to_hresult() {
                return Err(format!("ConnectNamedPipe: {err}"));
            }
        }
    }
    VIDEO_WROTE_AT.store(crate::recorder::now_ms(), Ordering::Relaxed);
    let frame = Duration::from_secs_f64(1.0 / fps as f64);
    let start = Instant::now();
    let mut n: u64 = 0;
    while !stop.load(Ordering::Relaxed) {
        let due = start + frame * n as u32;
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        } else if now - due > frame * 2 {
            // too slow: those moments are left out (ffmpeg repeats the last picture), so sound and picture stay together
            let lag = ((now - due).as_secs_f64() * fps as f64) as u64;
            LATE.fetch_add(1, Ordering::Relaxed);
            if n > fps as u64 {
                LOST.fetch_add(lag, Ordering::Relaxed);
            }
            n += lag;
        }
        FRAMES.fetch_add(1, Ordering::Relaxed);
        cap.grab();
        let tex = cap.convert((n % 2) as usize)?;
        let ok = unsafe { // SAFETY: the capture's own context and textures; WriteFile gets a slice that outlives it.
            back.push(ctx, tex);
            let frame = back.pull(ctx)?;
            // the sound counts from the first picture (ffmpeg starts the picture's clock here)
            crate::recorder::FIRST_PICTURE.lock().unwrap().get_or_insert_with(Instant::now);
            write_all(pipe, frame)
        };
        if !ok {
            break; // ffmpeg exited
        }
        VIDEO_WROTE_AT.store(crate::recorder::now_ms(), Ordering::Relaxed);
        n += 1;
    }
    Ok(())
}

/// Test hook: raw NV12 frames (w x h, read from `frames`) uploaded to GPU textures, standing in for the screen.
struct TestFrames {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    luid: LUID,
    vendor: u32,
    w: u32,
    h: u32,
    pool: Vec<ID3D11Texture2D>,
    staging: ID3D11Texture2D,
    frames: Box<dyn std::io::Read + Send>,
    buf: Vec<u8>,
    /// set when the frames run out
    done: Arc<AtomicBool>,
}

impl FrameSrc for TestFrames {
    fn device(&self) -> &ID3D11Device { &self.device }
    fn ctx(&self) -> &ID3D11DeviceContext { &self.ctx }
    fn luid(&self) -> LUID { self.luid }
    fn vendor(&self) -> u32 { self.vendor }
    fn out_w(&self) -> u32 { self.w }
    fn out_h(&self) -> u32 { self.h }
    fn grab(&mut self) {
        if self.frames.read_exact(&mut self.buf).is_err() {
            self.done.store(true, Ordering::Relaxed);
        }
    }
    fn convert(&self, i: usize) -> Result<&ID3D11Texture2D, String> {
        unsafe { // SAFETY: rows copied stay inside self.buf and the mapped staging texture (RowPitch per row).
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&self.staging, 0, D3D11_MAP_WRITE, 0, Some(&mut m)).map_err(e("Map staging"))?;
            let w = self.w as usize;
            for y in 0..self.h as usize * 3 / 2 {
                std::ptr::copy_nonoverlapping(self.buf.as_ptr().add(y * w), (m.pData as *mut u8).add(y * m.RowPitch as usize), w);
            }
            self.ctx.Unmap(&self.staging, 0);
            let t = &self.pool[i % self.pool.len()];
            self.ctx.CopyResource(t, &self.staging);
            Ok(t)
        }
    }
}

/// Test hook (headless end-to-end test, echo-core example `gpucap_test`): the recorder's real encoder loop (`encode`)
/// fed with raw NV12 frames (w x h) from `frames` instead of the screen, on the GPU with the most video memory.
/// Writes the encoded stream into `pipe` (the caller reads it); returns when the frames run out.
#[doc(hidden)]
pub fn encode_test(frames: Box<dyn std::io::Read + Send>, w: u32, h: u32, pipe: Pipe, o: Opts, log: Log) -> Result<(), String> {
    let pipe = HANDLE(pipe.0 as _);
    let r = (|| -> Result<(), String> {
        unsafe { // SAFETY: COM / Media Foundation / DXGI calls on objects made and owned here.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(e("MFStartup"))?;
            let fac: IDXGIFactory1 = CreateDXGIFactory1().map_err(e("DXGIFactory"))?;
            let mut best: Option<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> = None;
            let mut i = 0;
            while let Ok(a) = fac.EnumAdapters1(i) {
                let d = a.GetDesc1().map_err(e("GetDesc1"))?;
                if best.as_ref().map_or(true, |(_, b)| d.DedicatedVideoMemory > b.DedicatedVideoMemory) {
                    best = Some((a, d));
                }
                i += 1;
            }
            let (adapter, desc) = best.ok_or("no GPU")?;
            let (mut dev, mut ctx) = (None, None);
            D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION,
                Some(&mut dev), None, Some(&mut ctx)).map_err(e("D3D11CreateDevice"))?;
            let (device, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.ok_or("no device")?, ctx.ok_or("no context")?);
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let td = D3D11_TEXTURE2D_DESC {
                Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, CPUAccessFlags: 0, MiscFlags: 0,
            };
            let mut pool = Vec::new();
            for _ in 0..8 {
                let mut t = None;
                device.CreateTexture2D(&td, None, Some(&mut t)).map_err(e("CreateTexture2D"))?;
                pool.push(t.ok_or("no texture")?);
            }
            let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32, ..td };
            let mut st = None;
            device.CreateTexture2D(&sd, None, Some(&mut st)).map_err(e("CreateTexture2D staging"))?;
            let done = Arc::new(AtomicBool::new(false));
            let mut src = TestFrames {
                device, ctx, luid: desc.AdapterLuid, vendor: desc.VendorId, w, h, pool, staging: st.ok_or("no staging")?,
                frames, buf: vec![0; (w * h * 3 / 2) as usize], done: done.clone(),
            };
            log(&format!("gpu: TEST frames {w}x{h} @{}fps", o.fps));
            encode(&mut src, 8, pipe, &done, &o, log)
        }
    })();
    unsafe { // SAFETY: the pipe handle is ours and closed once, here.
        let _ = CloseHandle(pipe);
    }
    r
}
