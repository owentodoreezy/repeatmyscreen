//! Декодер H.264 из Media Foundation (`CLSID_MSH264DecoderMFT`, есть в Windows 10/11).
//!
//! Аппаратно: декодеру даётся устройство D3D11 (DXVA), кадры остаются в видеопамяти,
//! и при чтении Media Foundation копирует их в память – «сначала через копию»,
//! как в плане. Программно – тот же декодер без устройства.
//! Режим низкой задержки (`CODECAPI_AVLowLatencyMode`) обязателен: без него
//! декодер придерживает несколько кадров.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use stream::SpsInfo;
use viewer::{AccessUnit, Decoder, Frame};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

use crate::nv12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderMode {
    /// Аппаратно, если получится, иначе программно.
    Auto,
    Hardware,
    Software,
}

/// Аппаратный декодер уже отказал – дальше сразу программный.
static HARDWARE_BROKEN: AtomicBool = AtomicBool::new(false);
/// 100-нс единицы на кадр при 60 к/с: декодеру нужны возрастающие метки.
const FRAME_DURATION: i64 = 10_000_000 / 60;

struct OutputType {
    width: u32,
    height: u32,
    default_stride: Option<u32>,
    provides_samples: bool,
    buffer_size: u32,
}

pub struct MfDecoder {
    transform: IMFTransform,
    _manager: Option<IMFDXGIDeviceManager>,
    _device: Option<ID3D11Device>,
    hardware: bool,
    mode: DecoderMode,
    sps: SpsInfo,
    output: Option<OutputType>,
    frames_in: i64,
    /// Время образца → метка телефона: декодер может отдать кадр позже, чем получил.
    stamps: std::collections::VecDeque<(i64, u64)>,
    frames_out: u64,
    last_layout: Option<(u32, u32, usize)>,
}

// SAFETY: декодер создаётся и используется только в потоке декодера (COM MTA);
// трансформ H.264 из Media Foundation свободнопоточный.
unsafe impl Send for MfDecoder {}

fn hr(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// COM в этом потоке и Media Foundation в процессе – один раз.
fn init() -> Result<(), String> {
    // SAFETY: инициализация COM для текущего потока; повторный вызов безопасен.
    let res = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if res.is_err() {
        tracing::debug!("CoInitializeEx: {res:?}");
    }
    static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
    STARTED
        .get_or_init(|| {
            // SAFETY: запуск Media Foundation; парный MFShutdown не нужен до выхода.
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(hr("MFStartup"))
        })
        .clone()
}

fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

impl MfDecoder {
    pub fn create(sps: &SpsInfo, mode: DecoderMode) -> Result<Self, String> {
        init()?;
        let want_hw = match mode {
            DecoderMode::Software => false,
            DecoderMode::Hardware => true,
            DecoderMode::Auto => !HARDWARE_BROKEN.load(Ordering::Relaxed),
        };
        // SAFETY: COM и MF инициализированы в init, интерфейсы живут до конца
        // вызовов, а устройство и менеджер остаются в декодере до удаления MFT.
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .map_err(hr(
                    "декодер H.264 Media Foundation не найден (Windows N без Media Feature Pack?)",
                ))?;
            let attrs = transform.GetAttributes().map_err(hr("GetAttributes"))?;
            if let Err(e) = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1) {
                tracing::warn!("декодер: режим низкой задержки не включён – {e}");
            }
            let (manager, device) = if want_hw {
                match setup_d3d(&transform, &attrs) {
                    Ok((m, d)) => (Some(m), Some(d)),
                    Err(e) if mode == DecoderMode::Auto => {
                        tracing::warn!("декодер: аппаратный недоступен ({e}), работаю программно");
                        HARDWARE_BROKEN.store(true, Ordering::Relaxed);
                        (None, None)
                    }
                    Err(e) => return Err(e),
                }
            } else {
                (None, None)
            };

            let input = MFCreateMediaType().map_err(hr("MFCreateMediaType"))?;
            input
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(hr("тип входа"))?;
            input
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(hr("тип входа"))?;
            input
                .SetUINT64(&MF_MT_FRAME_SIZE, pack(sps.width, sps.height))
                .map_err(hr("размер входа"))?;
            input
                .SetUINT64(&MF_MT_FRAME_RATE, pack(60, 1))
                .map_err(hr("частота входа"))?;
            input
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(hr("развёртка входа"))?;
            transform
                .SetInputType(0, &input, 0)
                .map_err(hr("SetInputType"))?;

            let mut d = Self {
                transform,
                hardware: manager.is_some(),
                _manager: manager,
                _device: device,
                mode,
                sps: *sps,
                output: None,
                frames_in: 0,
                stamps: Default::default(),
                frames_out: 0,
                last_layout: None,
            };
            d.negotiate_output()?;
            d.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(hr("BEGIN_STREAMING"))?;
            d.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(hr("START_OF_STREAM"))?;
            Ok(d)
        }
    }

    /// Выбирает выход NV12 и запоминает его размеры.
    fn negotiate_output(&mut self) -> Result<(), String> {
        // SAFETY: transform принадлежит декодеру, тип выхода удерживается
        // до конца SetOutputType. Ошибки COM проверяем до чтения результатов.
        unsafe {
            let mut i = 0;
            let ty = loop {
                let t = self
                    .transform
                    .GetOutputAvailableType(0, i)
                    .map_err(hr("у декодера нет выхода NV12"))?;
                if t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    break t;
                }
                i += 1;
            };
            self.transform
                .SetOutputType(0, &ty, 0)
                .map_err(hr("SetOutputType"))?;
            let size = ty
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .map_err(hr("размер выхода"))?;
            let default_stride = ty
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .ok()
                .map(|s| (s as i32).unsigned_abs());
            let info = self
                .transform
                .GetOutputStreamInfo(0)
                .map_err(hr("GetOutputStreamInfo"))?;
            let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let out = OutputType {
                width: (size >> 32) as u32,
                height: size as u32,
                default_stride,
                provides_samples: info.dwFlags & provides != 0,
                buffer_size: info.cbSize,
            };
            tracing::info!(
                width = out.width,
                height = out.height,
                stride = ?out.default_stride,
                decoder_buffers = out.provides_samples,
                buffer_size = out.buffer_size,
                "декодер: выход NV12"
            );
            self.output = Some(out);
            Ok(())
        }
    }

    fn input_sample(&mut self, data: &[u8], ntp_timestamp: u64) -> Result<IMFSample, String> {
        // SAFETY: буфер Media Foundation заблокирован на время копирования, его длина
        // не меньше `data.len()` (создан с таким размером).
        unsafe {
            let sample = MFCreateSample().map_err(hr("MFCreateSample"))?;
            let buf =
                MFCreateMemoryBuffer(data.len() as u32).map_err(hr("MFCreateMemoryBuffer"))?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).map_err(hr("Lock"))?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buf.Unlock().map_err(hr("Unlock"))?;
            buf.SetCurrentLength(data.len() as u32)
                .map_err(hr("SetCurrentLength"))?;
            sample.AddBuffer(&buf).map_err(hr("AddBuffer"))?;
            sample
                .SetSampleTime(self.frames_in * FRAME_DURATION)
                .map_err(hr("SetSampleTime"))?;
            sample
                .SetSampleDuration(FRAME_DURATION)
                .map_err(hr("SetSampleDuration"))?;
            if self.stamps.len() >= 64 {
                self.stamps.pop_front();
            }
            self.stamps
                .push_back((self.frames_in * FRAME_DURATION, ntp_timestamp));
            self.frames_in += 1;
            Ok(sample)
        }
    }

    /// Забирает все готовые кадры.
    fn drain(&mut self, frames: &mut Vec<Frame>) -> Result<(), String> {
        let mut changes = 0;
        loop {
            let out = self.output.as_ref().ok_or("выход не выбран")?;
            let ours = if out.provides_samples {
                None
            } else {
                Some(alloc_sample(out.buffer_size)?)
            };
            let mut db = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(ours),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: один буфер вывода; образец и события забираем из ManuallyDrop ниже.
            let res = unsafe { self.transform.ProcessOutput(0, &mut db, &mut status) };
            // SAFETY: каждое поле забирается ровно один раз.
            let sample = unsafe { ManuallyDrop::take(&mut db[0].pSample) };
            // SAFETY: события принадлежат вызывающему, pEvents больше не читается.
            drop(unsafe { ManuallyDrop::take(&mut db[0].pEvents) });
            match res {
                Ok(()) => {
                    if let Some(s) = sample {
                        frames.push(self.read(&s)?);
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE && changes < 3 => {
                    changes += 1;
                    tracing::info!("декодер: формат выхода изменился");
                    self.negotiate_output()?;
                }
                Err(e) => return Err(format!("ProcessOutput: {e}")),
            }
        }
    }

    fn read(&mut self, sample: &IMFSample) -> Result<Frame, String> {
        let out = self.output.as_ref().ok_or("выход не выбран")?;
        let (data, stride, plane, how) = match read_2d(sample)? {
            Some((data, pitch)) => {
                let plane = nv12::plane_height(data.len(), pitch, out.height)?;
                (data, pitch, plane, "шаг от буфера")
            }
            None => {
                // Буфер не сообщает шаг – определяем по длине и типу.
                let data = read_contiguous(sample)?;
                let (stride, plane) =
                    nv12::layout(data.len(), out.width, out.height, out.default_stride)?;
                (data, stride, plane, "шаг по длине")
            }
        };
        let now = (stride, plane, data.len());
        if self.last_layout != Some(now) {
            tracing::info!(
                stride,
                plane_height = plane,
                bytes = data.len(),
                how,
                "декодер: раскладка кадра NV12"
            );
            self.last_layout = Some(now);
        }
        self.frames_out += 1;
        // SAFETY: образец получен от декодера и жив.
        let time = unsafe { sample.GetSampleTime() }.ok();
        let ntp_timestamp = time
            .and_then(|t| {
                while self.stamps.front().is_some_and(|&(s, _)| s < t) {
                    self.stamps.pop_front();
                }
                self.stamps
                    .front()
                    .filter(|&&(s, _)| s == t)
                    .map(|&(_, n)| n)
            })
            .unwrap_or(0);
        Ok(Frame {
            width: out.width,
            height: out.height,
            stride,
            uv_offset: stride as usize * plane as usize,
            data,
            color: self.sps.color,
            ntp_timestamp,
        })
    }

    /// Конец потока: забрать кадры, которые декодер ещё держит. Программный
    /// декодер иногда придерживает последний кадр до следующего.
    pub fn finish(&mut self) -> Result<Vec<Frame>, String> {
        // SAFETY: сообщение без параметров декодеру, которым владеем.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .map_err(hr("DRAIN"))?;
        }
        let mut frames = Vec::new();
        self.drain(&mut frames)?;
        Ok(frames)
    }

    fn decode_once(&mut self, au: &AccessUnit) -> Result<Vec<Frame>, String> {
        let sample = self.input_sample(&au.data, au.ntp_timestamp)?;
        let mut frames = Vec::new();
        let mut tries = 0;
        loop {
            // SAFETY: образец создан выше и живёт до конца вызова.
            match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                // Декодер полон: сначала забрать готовые кадры.
                Err(e) if e.code() == MF_E_NOTACCEPTING && tries < 3 => {
                    tries += 1;
                    self.drain(&mut frames)?;
                }
                Err(e) => return Err(format!("ProcessInput: {e}")),
            }
        }
        self.drain(&mut frames)?;
        Ok(frames)
    }
}

/// Кадр из буфера, который сам сообщает шаг строки (IMF2DBuffer2): так надёжно,
/// а по одной длине шаг не определить (48×64 и 64×48 занимают одинаково).
/// `None` – буфер такого не умеет.
fn read_2d(sample: &IMFSample) -> Result<Option<(Vec<u8>, u32)>, String> {
    // SAFETY: буфер заблокирован, пока копируем; длину и начало сообщил он сам.
    unsafe {
        if sample.GetBufferCount().map_err(hr("GetBufferCount"))? != 1 {
            return Ok(None);
        }
        let buf = sample.GetBufferByIndex(0).map_err(hr("GetBufferByIndex"))?;
        let Ok(buf2d) = buf.cast::<IMF2DBuffer2>() else {
            return Ok(None);
        };
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        let mut start = std::ptr::null_mut();
        let mut len = 0u32;
        buf2d
            .Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scan0,
                &mut pitch,
                &mut start,
                &mut len,
            )
            .map_err(hr("Lock2DSize"))?;
        let skip = (scan0 as usize).wrapping_sub(start as usize);
        let result = if pitch > 0 && skip <= len as usize {
            let data =
                viewer::frame::buffer_from(std::slice::from_raw_parts(scan0, len as usize - skip));
            Some((data, pitch as u32))
        } else {
            None // строки снизу вверх – для NV12 не бывает, но не гадаем
        };
        buf2d.Unlock2D().map_err(hr("Unlock2D"))?;
        Ok(result)
    }
}

fn read_contiguous(sample: &IMFSample) -> Result<Vec<u8>, String> {
    // SAFETY: буфер заблокирован, пока копируем `len` байт, которые он сообщил.
    unsafe {
        let buf = sample
            .ConvertToContiguousBuffer()
            .map_err(hr("ConvertToContiguousBuffer"))?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut ptr, None, Some(&mut len))
            .map_err(hr("Lock выхода"))?;
        let data = viewer::frame::buffer_from(std::slice::from_raw_parts(ptr, len as usize));
        buf.Unlock().map_err(hr("Unlock выхода"))?;
        Ok(data)
    }
}

impl Decoder for MfDecoder {
    fn decode(&mut self, au: &AccessUnit) -> Result<Vec<Frame>, String> {
        match self.decode_once(au) {
            // Аппаратный декодер не справился с первым же кадром – пробуем программный
            // с того же кадра (в нём SPS/PPS и ключевой кадр).
            Err(e) if self.hardware && self.frames_out == 0 && self.mode == DecoderMode::Auto => {
                tracing::warn!("декодер: аппаратный отказал ({e}), перехожу на программный");
                HARDWARE_BROKEN.store(true, Ordering::Relaxed);
                *self = Self::create(&self.sps, DecoderMode::Software)?;
                self.decode_once(au)
            }
            r => r,
        }
    }

    fn describe(&self) -> String {
        if self.hardware {
            "Media Foundation, аппаратно (D3D11)".into()
        } else {
            "Media Foundation, программно".into()
        }
    }
}

/// Устройство D3D11 для аппаратного декодирования.
/// SAFETY: transform и его атрибуты должны быть получены в текущем потоке COM.
unsafe fn setup_d3d(
    transform: &IMFTransform,
    attrs: &IMFAttributes,
) -> Result<(IMFDXGIDeviceManager, ID3D11Device), String> {
    // SAFETY: вызывающий передаёт живые интерфейсы; результаты проверяются.
    unsafe {
        if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
            return Err("декодер не умеет D3D11".into());
        }
        let mut device = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .map_err(hr("D3D11CreateDevice"))?;
        let device: ID3D11Device = device.ok_or("D3D11CreateDevice без устройства")?;
        // Устройство трогают и декодер, и Media Foundation при копировании.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let mut token = 0u32;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)
            .map_err(hr("MFCreateDXGIDeviceManager"))?;
        let manager: IMFDXGIDeviceManager = manager.ok_or("нет менеджера DXGI")?;
        manager
            .ResetDevice(&device, token)
            .map_err(hr("ResetDevice"))?;
        transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
            .map_err(hr("SET_D3D_MANAGER"))?;
        Ok((manager, device))
    }
}

fn alloc_sample(size: u32) -> Result<IMFSample, String> {
    // SAFETY: создание образца с буфером нужного размера.
    unsafe {
        let sample = MFCreateSample().map_err(hr("MFCreateSample"))?;
        let buf = MFCreateMemoryBuffer(size.max(1)).map_err(hr("MFCreateMemoryBuffer"))?;
        sample.AddBuffer(&buf).map_err(hr("AddBuffer"))?;
        Ok(sample)
    }
}
