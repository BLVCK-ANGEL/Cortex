use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use gpui_util::ResultExt;
use itertools::Itertools;
use windows::Win32::{
    Foundation::HMODULE,
    Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        },
        Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_DEBUG,
            D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
            D3D11_FEATURE_D3D10_X_HARDWARE_OPTIONS, D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS,
            D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
        },
        Dxgi::{
            CreateDXGIFactory2, DXGI_CREATE_FACTORY_DEBUG, DXGI_CREATE_FACTORY_FLAGS,
            IDXGIAdapter1, IDXGIFactory6,
        },
    },
};
use windows::core::Interface;

pub(crate) fn try_to_recover_from_device_lost<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    (0..5)
        .map(|i| {
            if i > 0 {
                // Add a small delay before retrying
                std::thread::sleep(std::time::Duration::from_millis(100 + i * 10));
            }
            f()
        })
        .find_or_last(Result::is_ok)
        .unwrap()
        .context("DirectXRenderer failed to recover from lost device after multiple attempts")
}

/// Packs an adapter's DXGI `LUID` into `((high as u32 as u64) << 32) | (low as u64)`.
pub(crate) fn adapter_luid(adapter: &IDXGIAdapter1) -> Option<u64> {
    let desc = unsafe { adapter.GetDesc1() }.ok()?;
    Some(((desc.AdapterLuid.HighPart as u32 as u64) << 32) | (desc.AdapterLuid.LowPart as u64))
}

#[derive(Clone)]
pub(crate) struct DirectXDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
}

/// DirectX devices that a thread may still be creating.
pub(crate) type SharedDirectXDevices = MadeOnce<DirectXDevices>;

/// A value that is made once, by a thread started for it or by the first caller that needs it. Clones share it.
pub(crate) struct MadeOnce<T: 'static> {
    value: Arc<OnceLock<Result<T>>>,
    make: fn() -> Result<T>,
}

impl<T> Clone for MadeOnce<T> {
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
            make: self.make,
        }
    }
}

impl<T: Send + Sync> MadeOnce<T> {
    /// Starts a thread that makes the value. Without the thread, the first [`get`](Self::get) makes it.
    pub(crate) fn start(name: &str, make: fn() -> Result<T>) -> Self {
        let this = Self {
            value: Arc::default(),
            make,
        };
        let started = this.clone();
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                started.get().ok();
            })
            .log_err();
        this
    }

    /// The value, waiting while another thread makes it.
    pub(crate) fn get(&self) -> std::result::Result<&T, &anyhow::Error> {
        self.value.get_or_init(self.make).as_ref()
    }

    /// Whether [`get`](Self::get) returns without waiting.
    pub(crate) fn is_ready(&self) -> bool {
        self.value.get().is_some()
    }
}

impl SharedDirectXDevices {
    pub(crate) fn create_on_thread() -> Self {
        Self::start("DirectXDevices", Self::create)
    }

    fn create() -> Result<DirectXDevices> {
        DirectXDevices::new().context("Creating DirectX devices")
    }

    /// The devices, waiting while they are being created.
    ///
    /// # Panics
    ///
    /// Panics if DirectX can't be initialized, since the app can't draw.
    pub(crate) fn wait(&self) -> &DirectXDevices {
        self.get()
            .unwrap_or_else(|error| panic!("failed to initialize DirectX: {error:#}"))
    }
}

impl From<DirectXDevices> for SharedDirectXDevices {
    fn from(devices: DirectXDevices) -> Self {
        Self {
            value: Arc::new(OnceLock::from(Ok(devices))),
            make: Self::create,
        }
    }
}

impl DirectXDevices {
    pub(crate) fn new() -> Result<Self> {
        let debug_layer_available = check_debug_layer_available();
        let dxgi_factory =
            get_dxgi_factory(debug_layer_available).context("Creating DXGI factory")?;
        let (adapter, device, device_context, feature_level) =
            get_adapter(&dxgi_factory, debug_layer_available).context("Getting DXGI adapter")?;
        match feature_level {
            D3D_FEATURE_LEVEL_11_1 => {
                log::info!("Created device with Direct3D 11.1 feature level.")
            }
            D3D_FEATURE_LEVEL_11_0 => {
                log::info!("Created device with Direct3D 11.0 feature level.")
            }
            D3D_FEATURE_LEVEL_10_1 => {
                log::info!("Created device with Direct3D 10.1 feature level.")
            }
            _ => unreachable!(),
        }

        Ok(Self {
            adapter,
            dxgi_factory,
            device,
            device_context,
        })
    }
}

#[inline]
fn check_debug_layer_available() -> bool {
    #[cfg(debug_assertions)]
    {
        use windows::Win32::Graphics::Dxgi::{DXGIGetDebugInterface1, IDXGIInfoQueue};

        unsafe { DXGIGetDebugInterface1::<IDXGIInfoQueue>(0) }
            .log_err()
            .is_some()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

#[inline]
fn get_dxgi_factory(debug_layer_available: bool) -> Result<IDXGIFactory6> {
    let factory_flag = if debug_layer_available {
        DXGI_CREATE_FACTORY_DEBUG
    } else {
        #[cfg(debug_assertions)]
        log::warn!(
            "Failed to get DXGI debug interface. DirectX debugging features will be disabled."
        );
        DXGI_CREATE_FACTORY_FLAGS::default()
    };
    unsafe { Ok(CreateDXGIFactory2(factory_flag)?) }
}

#[inline]
fn get_adapter(
    dxgi_factory: &IDXGIFactory6,
    debug_layer_available: bool,
) -> Result<(
    IDXGIAdapter1,
    ID3D11Device,
    ID3D11DeviceContext,
    D3D_FEATURE_LEVEL,
)> {
    for adapter_index in 0.. {
        let adapter: IDXGIAdapter1 = unsafe { dxgi_factory.EnumAdapters(adapter_index)?.cast()? };
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let gpu_name = String::from_utf16_lossy(&desc.Description)
                .trim_matches(char::from(0))
                .to_string();
            log::info!("Using GPU: {}", gpu_name);
        }
        // Check to see whether the adapter supports Direct3D 11 and create
        // the device if it does.
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut feature_level = D3D_FEATURE_LEVEL::default();
        if let Some(device) = get_device(
            &adapter,
            Some(&mut context),
            Some(&mut feature_level),
            debug_layer_available,
        )
        .log_err()
        {
            return Ok((adapter, device, context.unwrap(), feature_level));
        }
    }

    unreachable!()
}

#[inline]
fn get_device(
    adapter: &IDXGIAdapter1,
    context: Option<*mut Option<ID3D11DeviceContext>>,
    feature_level: Option<*mut D3D_FEATURE_LEVEL>,
    debug_layer_available: bool,
) -> Result<ID3D11Device> {
    let mut device: Option<ID3D11Device> = None;
    let mut device_flags = if debug_layer_available {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_DEBUG
    } else {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT
    };
    // The driver starts no worker threads of its own for this device: the window is drawn from one thread, and
    // some drivers start more than a dozen. `CORTEX_D3D_DRIVER_THREADS` leaves the driver its own choice.
    if std::env::var_os("CORTEX_D3D_DRIVER_THREADS").is_none() {
        device_flags |= D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS;
    }
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            device_flags,
            // 4x MSAA is required for Direct3D Feature Level 10.1 or better
            Some(&[
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
            ]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            feature_level,
            context,
        )?;
    }
    let device = device.unwrap();
    let mut data = D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS::default();
    unsafe {
        device
            .CheckFeatureSupport(
                D3D11_FEATURE_D3D10_X_HARDWARE_OPTIONS,
                &mut data as *mut _ as _,
                std::mem::size_of::<D3D11_FEATURE_DATA_D3D10_X_HARDWARE_OPTIONS>() as u32,
            )
            .context("Checking GPU device feature support")?;
    }
    if data
        .ComputeShaders_Plus_RawAndStructuredBuffers_Via_Shader_4_x
        .as_bool()
    {
        Ok(device)
    } else {
        Err(anyhow::anyhow!(
            "Required feature StructuredBuffer is not supported by GPU/driver"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn a_shared_value_is_made_once_and_everyone_waits_for_it() {
        static MADE: AtomicU32 = AtomicU32::new(0);
        let shared = MadeOnce::start("made-once", || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            Ok(MADE.fetch_add(1, Ordering::SeqCst))
        });
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let shared = shared.clone();
                std::thread::spawn(move || *shared.get().unwrap())
            })
            .collect();
        assert_eq!(*shared.get().unwrap(), 0);
        for reader in readers {
            assert_eq!(reader.join().unwrap(), 0);
        }
        assert!(shared.is_ready());
        assert_eq!(MADE.load(Ordering::SeqCst), 1);
    }

    /// Devices that cannot be created on the thread end the app with the message they always did.
    #[test]
    fn failed_devices_are_reported_by_the_first_one_to_need_them() {
        let devices = SharedDirectXDevices::start("DirectXDevices", || {
            Err(anyhow::anyhow!("no adapter").context("Creating DirectX devices"))
        });
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            devices.wait();
        }))
        .unwrap_err();
        assert_eq!(
            panic.downcast_ref::<String>().unwrap(),
            "failed to initialize DirectX: Creating DirectX devices: no adapter"
        );
        assert!(devices.get().is_err());
    }
}
