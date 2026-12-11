//! Prints the audio output devices
use windows::Win32::{
    Devices::FunctionDiscovery::{
        PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName, PKEY_DeviceInterface_FriendlyName,
    },
    Foundation::PROPERTYKEY,
    Media::{
        Audio::{
            AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED,
            DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED, IAudioClient, IMMDevice,
            IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEXTENSIBLE, eRender,
        },
        KernelStreaming::{
            SPEAKER_BACK_LEFT, SPEAKER_BACK_RIGHT, SPEAKER_FRONT_CENTER, SPEAKER_FRONT_LEFT,
            SPEAKER_FRONT_RIGHT, SPEAKER_LOW_FREQUENCY, SPEAKER_SIDE_LEFT, SPEAKER_SIDE_RIGHT,
        },
    },
    System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, COINIT_SPEED_OVER_MEMORY, CoCreateInstance,
        CoInitializeEx, CoTaskMemFree, STGM_READ,
    },
};

pub fn run() -> windows::core::Result<i32> {
    let mut states = 0;
    for arg in std::env::args().skip(1) {
        states |= match arg.to_lowercase().replace(' ', "-").as_str() {
            "active" => DEVICE_STATE_ACTIVE,
            "disabled" => DEVICE_STATE_DISABLED,
            "unplugged" => DEVICE_STATE_UNPLUGGED,
            "not-present" => DEVICE_STATE_NOTPRESENT,
            _ => {
                println!(
                    "==== Help ====\nUsage:\n    audio-info [Active|Disabled|Unplugged|Not-Present]"
                );
                return Ok(2);
            }
        }
        .0;
    }
    let states = if states == 0 {
        DEVICE_STATE_ACTIVE
    } else {
        DEVICE_STATE(states)
    };

    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED | COINIT_SPEED_OVER_MEMORY).ok()?;
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = devices.EnumAudioEndpoints(eRender, states)?;
        let count = devices.GetCount()?;
        println!("====== Found {count} audio devices ======");
        for i in 0..count {
            print_device(&devices.Item(i)?)?;
        }
    }
    Ok(0)
}

unsafe fn print_device(device: &IMMDevice) -> windows::core::Result<()> {
    unsafe {
        let id = device.GetId()?;
        let properties = device.OpenPropertyStore(STGM_READ)?;
        let read_property = |key: PROPERTYKEY| match properties.GetValue(&key) {
            Ok(value) if !value.is_empty() => value.to_string(),
            _ => "Unknown".into(),
        };
        println!("===== Device =====");
        println!("Device ID           : {}", id.display());
        println!(
            "Device name         : {}",
            read_property(PKEY_Device_FriendlyName)
        );
        println!(
            "Adapter name        : {}",
            read_property(PKEY_DeviceInterface_FriendlyName)
        );
        println!(
            "Device description  : {}",
            read_property(PKEY_Device_DeviceDesc)
        );
        println!(
            "Device state        : {}",
            match device.GetState()? {
                DEVICE_STATE_ACTIVE => "Active",
                DEVICE_STATE_DISABLED => "Disabled",
                DEVICE_STATE_UNPLUGGED => "Unplugged",
                DEVICE_STATE_NOTPRESENT => "Not present",
                _ => "Unknown",
            }
        );
        println!(
            "Current format      : {}\n",
            find_format(device).unwrap_or("Unknown")
        );
        CoTaskMemFree(Some(id.0.cast()));
    }
    Ok(())
}

unsafe fn find_format(device: &IMMDevice) -> Option<&'static str> {
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    const FRONT: u32 = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT;
    const BACK: u32 = SPEAKER_BACK_LEFT | SPEAKER_BACK_RIGHT;
    const SIDE: u32 = SPEAKER_SIDE_LEFT | SPEAKER_SIDE_RIGHT;
    const CENTER: u32 = SPEAKER_FRONT_CENTER | SPEAKER_LOW_FREQUENCY;

    // A shared stream only opens with the channel layout the device is set to
    [
        ("Mono", SPEAKER_FRONT_CENTER),
        ("Stereo", FRONT),
        ("Quadraphonic", FRONT | BACK),
        ("Surround 5.1 (Side)", FRONT | CENTER | SIDE),
        ("Surround 5.1 (Back)", FRONT | CENTER | BACK),
        ("Surround 7.1", FRONT | CENTER | BACK | SIDE),
    ]
    .into_iter()
    .find(|&(_, speakers)| unsafe {
        let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
            return false;
        };
        let Ok(format) = client.GetMixFormat() else {
            return false;
        };
        let channels = speakers.count_ones() as u16;
        (*format).nChannels = channels;
        (*format).nBlockAlign = channels * (*format).wBitsPerSample / 8;
        (*format).nAvgBytesPerSec = (*format).nSamplesPerSec * (*format).nBlockAlign as u32;
        if (*format).wFormatTag == WAVE_FORMAT_EXTENSIBLE {
            (*format.cast::<WAVEFORMATEXTENSIBLE>()).dwChannelMask = speakers;
        }
        let opened = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            0,
            0,
            format,
            None,
        );
        CoTaskMemFree(Some(format.cast()));
        opened.is_ok()
    })
    .map(|(name, _)| name)
}
