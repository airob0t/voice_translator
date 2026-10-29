#![cfg_attr(not(target_os = "windows"), forbid(unsafe_code))]
#![deny(unsafe_op_in_unsafe_fn)]

//! Native Windows runtime APIs used by the app.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PnpAudioDevice {
    pub device_id: String,
    pub pnp_class: Option<String>,
    pub hardware_ids: Vec<String>,
    pub parent: Option<String>,
}

pub use xingyi_core::{
    WINDOWS_CABLE_A_DRIVER_HARDWARE_ID, WINDOWS_CABLE_A_INPUT_DEVICE,
    WINDOWS_CABLE_A_OUTPUT_DEVICE, WINDOWS_CABLE_B_DRIVER_HARDWARE_ID,
    WINDOWS_CABLE_B_INPUT_DEVICE, WINDOWS_CABLE_B_OUTPUT_DEVICE,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemAudioDevice {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemAudioRoleDefaults {
    pub console: Option<SystemAudioDevice>,
    pub multimedia: Option<SystemAudioDevice>,
    pub communications: Option<SystemAudioDevice>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemAudioDefaults {
    pub input: Option<SystemAudioRoleDefaults>,
    pub output: Option<SystemAudioRoleDefaults>,
}

#[cfg(target_os = "windows")]
pub use imp::configure_system_audio_translation;
#[cfg(target_os = "windows")]
pub use imp::list_pnp_audio_devices;
#[cfg(target_os = "windows")]
pub use imp::open_url_in_default_browser;
#[cfg(target_os = "windows")]
pub use imp::restore_system_audio_defaults;

#[cfg(not(target_os = "windows"))]
pub fn list_pnp_audio_devices() -> Result<Vec<PnpAudioDevice>, String> {
    Err("PnP audio device enumeration is only supported on Windows".into())
}

#[cfg(not(target_os = "windows"))]
pub fn open_url_in_default_browser(_url: &str) -> Result<(), String> {
    Err("Opening URLs through native Windows APIs is only supported on Windows".into())
}

#[cfg(not(target_os = "windows"))]
pub fn configure_system_audio_translation(
    _configure_input: bool,
    _configure_output: bool,
) -> Result<SystemAudioDefaults, String> {
    Err("System audio default device configuration is only supported on Windows".into())
}

#[cfg(not(target_os = "windows"))]
pub fn restore_system_audio_defaults(_defaults: &SystemAudioDefaults) -> Result<(), String> {
    Err("System audio default device restoration is only supported on Windows".into())
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{
        decode_utf16_string, decode_utf16_string_list, missing_original_default_role,
        original_default_device_missing_message, pnp_class_is_audio, shell_execute_succeeded,
        windows_endpoint_id_matches_pnp_device_id, windows_translator_target_from_pnp_devices,
        PnpAudioDevice, SystemAudioDefaults, SystemAudioDevice, SystemAudioRoleDefaults,
        WindowsAudioEndpointDirection, WINDOWS_CABLE_A_DRIVER_HARDWARE_ID,
        WINDOWS_CABLE_A_OUTPUT_DEVICE, WINDOWS_CABLE_B_DRIVER_HARDWARE_ID,
        WINDOWS_CABLE_B_INPUT_DEVICE,
    };
    use std::ffi::c_void;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::core::GUID;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
        SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW, DIGCF_ALLCLASSES, DIGCF_PRESENT,
        HDEVINFO, SP_DEVINFO_DATA,
    };
    use windows_sys::Win32::Devices::Properties::{
        DEVPKEY_Device_Class, DEVPKEY_Device_HardwareIds, DEVPKEY_Device_Parent, DEVPROPKEY,
        DEVPROPTYPE, DEVPROP_TYPE_STRING, DEVPROP_TYPE_STRING_INDIRECT, DEVPROP_TYPE_STRING_LIST,
    };
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_INSUFFICIENT_BUFFER, ERROR_NOT_FOUND, ERROR_NO_MORE_ITEMS,
    };
    use windows_sys::Win32::Media::Audio::{
        eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, ERole,
        DEVICE_STATE_ACTIVE,
    };
    use windows_sys::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    const INVALID_HDEVINFO: HDEVINFO = -1isize;
    const E_NOTFOUND: windows_sys::core::HRESULT = 0x8007_0490_u32 as i32;
    const RPC_E_CHANGED_MODE: windows_sys::core::HRESULT = 0x8001_0106_u32 as i32;
    const CLSID_MM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
    const IID_IMM_DEVICE_ENUMERATOR: GUID = GUID::from_u128(0xa95664d2_9614_4f35_a746_de8db63617e6);
    const CLSID_POLICY_CONFIG_CLIENT: GUID =
        GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
    const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
    const WINDOWS_AUDIO_ROLES: &[(&str, ERole)] = &[
        ("控制台", eConsole),
        ("多媒体", eMultimedia),
        ("通信", eCommunications),
    ];

    pub fn list_pnp_audio_devices() -> Result<Vec<PnpAudioDevice>, String> {
        let device_info_set = unsafe {
            SetupDiGetClassDevsW(null(), null(), null_mut(), DIGCF_PRESENT | DIGCF_ALLCLASSES)
        };
        if device_info_set == INVALID_HDEVINFO {
            return Err(last_error("SetupDiGetClassDevsW"));
        }

        let device_info_set = DeviceInfoSet(device_info_set);
        let mut devices = Vec::new();
        let mut index = 0;

        loop {
            let mut data = devinfo_data();
            let ok = unsafe { SetupDiEnumDeviceInfo(device_info_set.0, index, &mut data) };
            if ok == 0 {
                let error = unsafe { GetLastError() };
                if error == ERROR_NO_MORE_ITEMS {
                    break;
                }
                return Err(format_windows_error("SetupDiEnumDeviceInfo", error));
            }
            index += 1;

            let pnp_class =
                get_optional_string_property(device_info_set.0, &data, &DEVPKEY_Device_Class)?;
            if !pnp_class.as_deref().is_some_and(pnp_class_is_audio) {
                continue;
            }

            let device_id = get_device_instance_id(device_info_set.0, &data)?;
            let hardware_ids =
                get_string_list_property(device_info_set.0, &data, &DEVPKEY_Device_HardwareIds)?
                    .unwrap_or_default();
            let parent =
                get_optional_string_property(device_info_set.0, &data, &DEVPKEY_Device_Parent)?;

            devices.push(PnpAudioDevice {
                device_id,
                pnp_class,
                hardware_ids,
                parent,
            });
        }

        Ok(devices)
    }

    pub fn open_url_in_default_browser(url: &str) -> Result<(), String> {
        let operation = wide_null("open");
        let file = wide_null(url);
        let result = unsafe {
            ShellExecuteW(
                null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        let result_code = result as isize;
        if !shell_execute_succeeded(result_code) {
            return Err(format!("ShellExecuteW failed with code {result_code}"));
        }

        Ok(())
    }

    pub fn configure_system_audio_translation(
        configure_input: bool,
        configure_output: bool,
    ) -> Result<SystemAudioDefaults, String> {
        if !configure_input && !configure_output {
            return Err("当前模式不需要系统音频翻译".into());
        }

        let com = ComApartment::init()?;
        let audio = AudioDeviceClient::new(&com)?;
        let pnp_devices = list_pnp_audio_devices()?;
        let mut original = SystemAudioDefaults::default();

        let input_target = if configure_input {
            original.input = Some(audio.role_defaults(eCapture)?);
            let active = audio.active_endpoint_ids(eCapture)?;
            Some(windows_translator_target_from_pnp_devices(
                &pnp_devices,
                &active,
                WINDOWS_CABLE_A_DRIVER_HARDWARE_ID,
                WindowsAudioEndpointDirection::Capture,
                WINDOWS_CABLE_A_OUTPUT_DEVICE,
            )?)
        } else {
            None
        };
        let output_target = if configure_output {
            original.output = Some(audio.role_defaults(eRender)?);
            let active = audio.active_endpoint_ids(eRender)?;
            Some(windows_translator_target_from_pnp_devices(
                &pnp_devices,
                &active,
                WINDOWS_CABLE_B_DRIVER_HARDWARE_ID,
                WindowsAudioEndpointDirection::Render,
                WINDOWS_CABLE_B_INPUT_DEVICE,
            )?)
        } else {
            None
        };

        if let Err(err) =
            audio.apply_system_audio_translation(input_target.as_ref(), output_target.as_ref())
        {
            let _ = restore_system_audio_defaults(&original);
            return Err(err);
        }

        Ok(original)
    }

    pub fn restore_system_audio_defaults(defaults: &SystemAudioDefaults) -> Result<(), String> {
        let com = ComApartment::init()?;
        let audio = AudioDeviceClient::new(&com)?;
        if let Some(input) = &defaults.input {
            audio.restore_role_defaults(eCapture, "麦克风", input)?;
        }
        if let Some(output) = &defaults.output {
            audio.restore_role_defaults(eRender, "扬声器", output)?;
        }
        Ok(())
    }

    struct AudioDeviceClient<'a> {
        _com: &'a ComApartment,
        enumerator: ComPtr<IMMDeviceEnumerator>,
        policy: ComPtr<IPolicyConfig>,
    }

    impl<'a> AudioDeviceClient<'a> {
        fn new(com: &'a ComApartment) -> Result<Self, String> {
            Ok(Self {
                _com: com,
                enumerator: create_mm_device_enumerator()?,
                policy: create_policy_config()?,
            })
        }

        fn active_endpoint_ids(&self, flow: EDataFlow) -> Result<Vec<String>, String> {
            let mut collection = null_mut();
            check_hresult(
                unsafe {
                    ((*(*self.enumerator.as_ptr()).vtbl).EnumAudioEndpoints)(
                        self.enumerator.as_ptr(),
                        flow,
                        DEVICE_STATE_ACTIVE,
                        &mut collection,
                    )
                },
                "IMMDeviceEnumerator::EnumAudioEndpoints",
            )?;
            let collection = unsafe { ComPtr::<IMMDeviceCollection>::from_raw(collection) };
            let mut count = 0_u32;
            check_hresult(
                unsafe {
                    ((*(*collection.as_ptr()).vtbl).GetCount)(collection.as_ptr(), &mut count)
                },
                "IMMDeviceCollection::GetCount",
            )?;

            let mut ids = Vec::new();
            for index in 0..count {
                let mut device = null_mut();
                check_hresult(
                    unsafe {
                        ((*(*collection.as_ptr()).vtbl).Item)(
                            collection.as_ptr(),
                            index,
                            &mut device,
                        )
                    },
                    "IMMDeviceCollection::Item",
                )?;
                let device = unsafe { ComPtr::<IMMDevice>::from_raw(device) };
                ids.push(device_id(&device)?);
            }
            Ok(ids)
        }

        fn role_defaults(&self, flow: EDataFlow) -> Result<SystemAudioRoleDefaults, String> {
            Ok(SystemAudioRoleDefaults {
                console: self.default_endpoint(flow, eConsole)?,
                multimedia: self.default_endpoint(flow, eMultimedia)?,
                communications: self.default_endpoint(flow, eCommunications)?,
            })
        }

        fn default_endpoint(
            &self,
            flow: EDataFlow,
            role: ERole,
        ) -> Result<Option<SystemAudioDevice>, String> {
            let mut device = null_mut();
            let hr = unsafe {
                ((*(*self.enumerator.as_ptr()).vtbl).GetDefaultAudioEndpoint)(
                    self.enumerator.as_ptr(),
                    flow,
                    role,
                    &mut device,
                )
            };
            if hr == E_NOTFOUND {
                return Ok(None);
            }
            check_hresult(hr, "IMMDeviceEnumerator::GetDefaultAudioEndpoint")?;
            let device = unsafe { ComPtr::<IMMDevice>::from_raw(device) };
            let id = device_id(&device)?;
            Ok(Some(SystemAudioDevice {
                name: windows_default_endpoint_name(flow, role),
                id,
            }))
        }

        fn apply_system_audio_translation(
            &self,
            input_target: Option<&SystemAudioDevice>,
            output_target: Option<&SystemAudioDevice>,
        ) -> Result<(), String> {
            if let Some(target) = input_target {
                self.set_all_roles(target)?;
                self.verify_all_roles(eCapture, &target.id)?;
            }
            if let Some(target) = output_target {
                self.set_all_roles(target)?;
                self.verify_all_roles(eRender, &target.id)?;
            }
            Ok(())
        }

        fn restore_role_defaults(
            &self,
            flow: EDataFlow,
            slot: &'static str,
            defaults: &SystemAudioRoleDefaults,
        ) -> Result<(), String> {
            let active = self.active_endpoint_ids(flow)?;
            if let Some(role) = missing_original_default_role(defaults, &active) {
                return Err(original_default_device_missing_message(slot, role));
            }

            if let Some(device) = &defaults.console {
                self.set_default_endpoint(&device.id, eConsole)?;
            }
            if let Some(device) = &defaults.multimedia {
                self.set_default_endpoint(&device.id, eMultimedia)?;
            }
            if let Some(device) = &defaults.communications {
                self.set_default_endpoint(&device.id, eCommunications)?;
            }
            Ok(())
        }

        fn set_all_roles(&self, device: &SystemAudioDevice) -> Result<(), String> {
            for (_, role) in WINDOWS_AUDIO_ROLES {
                self.set_default_endpoint(&device.id, *role)?;
            }
            Ok(())
        }

        fn set_default_endpoint(&self, endpoint_id: &str, role: ERole) -> Result<(), String> {
            let endpoint_id = wide_null(endpoint_id);
            check_hresult(
                unsafe {
                    ((*(*self.policy.as_ptr()).vtbl).SetDefaultEndpoint)(
                        self.policy.as_ptr(),
                        endpoint_id.as_ptr(),
                        role,
                    )
                },
                "IPolicyConfig::SetDefaultEndpoint",
            )
        }

        fn verify_all_roles(&self, flow: EDataFlow, endpoint_id: &str) -> Result<(), String> {
            for (label, role) in WINDOWS_AUDIO_ROLES {
                let actual = self
                    .default_endpoint(flow, *role)?
                    .ok_or_else(|| format!("设置 Windows 默认音频设备后未找到{label}默认设备"))?;
                if !windows_endpoint_id_matches_pnp_device_id(&actual.id, endpoint_id) {
                    return Err(format!(
                        "设置 Windows 默认音频设备失败：{label}默认设备未切换到目标设备"
                    ));
                }
            }
            Ok(())
        }
    }

    #[allow(non_snake_case)]
    #[repr(C)]
    struct IUnknownVtbl {
        QueryInterface: usize,
        AddRef: usize,
        Release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IUnknown {
        vtbl: *const IUnknownVtbl,
    }

    #[allow(non_snake_case)]
    #[repr(C)]
    struct IMMDeviceEnumeratorVtbl {
        parent: IUnknownVtbl,
        EnumAudioEndpoints: unsafe extern "system" fn(
            *mut IMMDeviceEnumerator,
            EDataFlow,
            u32,
            *mut *mut IMMDeviceCollection,
        ) -> windows_sys::core::HRESULT,
        GetDefaultAudioEndpoint: unsafe extern "system" fn(
            *mut IMMDeviceEnumerator,
            EDataFlow,
            ERole,
            *mut *mut IMMDevice,
        ) -> windows_sys::core::HRESULT,
        GetDevice: usize,
        RegisterEndpointNotificationCallback: usize,
        UnregisterEndpointNotificationCallback: usize,
    }

    #[repr(C)]
    struct IMMDeviceEnumerator {
        vtbl: *const IMMDeviceEnumeratorVtbl,
    }

    #[allow(non_snake_case)]
    #[repr(C)]
    struct IMMDeviceCollectionVtbl {
        parent: IUnknownVtbl,
        GetCount: unsafe extern "system" fn(
            *mut IMMDeviceCollection,
            *mut u32,
        ) -> windows_sys::core::HRESULT,
        Item: unsafe extern "system" fn(
            *mut IMMDeviceCollection,
            u32,
            *mut *mut IMMDevice,
        ) -> windows_sys::core::HRESULT,
    }

    #[repr(C)]
    struct IMMDeviceCollection {
        vtbl: *const IMMDeviceCollectionVtbl,
    }

    #[allow(non_snake_case)]
    #[repr(C)]
    struct IMMDeviceVtbl {
        parent: IUnknownVtbl,
        Activate: usize,
        OpenPropertyStore: usize,
        GetId: unsafe extern "system" fn(
            *mut IMMDevice,
            *mut windows_sys::core::PWSTR,
        ) -> windows_sys::core::HRESULT,
        GetState: usize,
    }

    #[repr(C)]
    struct IMMDevice {
        vtbl: *const IMMDeviceVtbl,
    }

    #[allow(non_snake_case)]
    #[repr(C)]
    struct IPolicyConfigVtbl {
        parent: IUnknownVtbl,
        GetMixFormat: usize,
        GetDeviceFormat: usize,
        ResetDeviceFormat: usize,
        SetDeviceFormat: usize,
        GetProcessingPeriod: usize,
        SetProcessingPeriod: usize,
        GetShareMode: usize,
        SetShareMode: usize,
        GetPropertyValue: usize,
        SetPropertyValue: usize,
        SetDefaultEndpoint: unsafe extern "system" fn(
            *mut IPolicyConfig,
            windows_sys::core::PCWSTR,
            ERole,
        ) -> windows_sys::core::HRESULT,
        SetEndpointVisibility: usize,
    }

    #[repr(C)]
    struct IPolicyConfig {
        vtbl: *const IPolicyConfigVtbl,
    }

    struct ComPtr<T> {
        ptr: *mut T,
    }

    impl<T> ComPtr<T> {
        unsafe fn from_raw(ptr: *mut T) -> Self {
            debug_assert!(!ptr.is_null());
            Self { ptr }
        }

        fn as_ptr(&self) -> *mut T {
            self.ptr
        }
    }

    impl<T> Drop for ComPtr<T> {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                unsafe {
                    let unknown = self.ptr as *mut IUnknown;
                    ((*(*unknown).vtbl).Release)(unknown as *mut c_void);
                }
            }
        }
    }

    struct ComApartment {
        uninitialize: bool,
    }

    impl ComApartment {
        fn init() -> Result<Self, String> {
            let hr = unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) };
            if succeeded(hr) {
                return Ok(Self { uninitialize: true });
            }
            if hr == RPC_E_CHANGED_MODE {
                return Ok(Self {
                    uninitialize: false,
                });
            }
            Err(format_hresult("CoInitializeEx", hr))
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            if self.uninitialize {
                unsafe { CoUninitialize() };
            }
        }
    }

    fn create_mm_device_enumerator() -> Result<ComPtr<IMMDeviceEnumerator>, String> {
        let mut ptr = null_mut();
        check_hresult(
            unsafe {
                CoCreateInstance(
                    &CLSID_MM_DEVICE_ENUMERATOR,
                    null_mut(),
                    CLSCTX_ALL,
                    &IID_IMM_DEVICE_ENUMERATOR,
                    &mut ptr,
                )
            },
            "CoCreateInstance(MMDeviceEnumerator)",
        )?;
        Ok(unsafe { ComPtr::<IMMDeviceEnumerator>::from_raw(ptr.cast()) })
    }

    fn create_policy_config() -> Result<ComPtr<IPolicyConfig>, String> {
        let mut ptr = null_mut();
        check_hresult(
            unsafe {
                CoCreateInstance(
                    &CLSID_POLICY_CONFIG_CLIENT,
                    null_mut(),
                    CLSCTX_ALL,
                    &IID_IPOLICY_CONFIG,
                    &mut ptr,
                )
            },
            "CoCreateInstance(PolicyConfig)",
        )?;
        Ok(unsafe { ComPtr::<IPolicyConfig>::from_raw(ptr.cast()) })
    }

    fn device_id(device: &ComPtr<IMMDevice>) -> Result<String, String> {
        let mut id = null_mut();
        check_hresult(
            unsafe { ((*(*device.as_ptr()).vtbl).GetId)(device.as_ptr(), &mut id) },
            "IMMDevice::GetId",
        )?;
        let value = unsafe { pwstr_to_string(id) };
        unsafe {
            CoTaskMemFree(id.cast());
        }
        Ok(value)
    }

    unsafe fn pwstr_to_string(ptr: windows_sys::core::PWSTR) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0;
        while unsafe { *ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        String::from_utf16_lossy(slice)
    }

    fn check_hresult(hr: windows_sys::core::HRESULT, context: &str) -> Result<(), String> {
        if succeeded(hr) {
            Ok(())
        } else {
            Err(format_hresult(context, hr))
        }
    }

    fn succeeded(hr: windows_sys::core::HRESULT) -> bool {
        hr >= 0
    }

    fn format_hresult(context: &str, hr: windows_sys::core::HRESULT) -> String {
        let code = hr as u32;
        if (code & 0xFFFF_0000) == 0x8007_0000 {
            let win32 = (code & 0xFFFF) as i32;
            return format!(
                "{context} failed with HRESULT 0x{code:08X}: {}",
                std::io::Error::from_raw_os_error(win32)
            );
        }
        format!("{context} failed with HRESULT 0x{code:08X}")
    }

    fn windows_default_endpoint_name(flow: EDataFlow, role: ERole) -> String {
        let flow_label = if flow == eCapture {
            "麦克风"
        } else {
            "扬声器"
        };
        let role_label = WINDOWS_AUDIO_ROLES
            .iter()
            .find_map(|(label, candidate)| (*candidate == role).then_some(*label))
            .unwrap_or("未知角色");
        format!("Windows 默认{flow_label}（{role_label}）")
    }

    struct DeviceInfoSet(HDEVINFO);

    impl Drop for DeviceInfoSet {
        fn drop(&mut self) {
            unsafe {
                SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }

    fn devinfo_data() -> SP_DEVINFO_DATA {
        SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ClassGuid: GUID::from_u128(0),
            DevInst: 0,
            Reserved: 0,
        }
    }

    fn get_device_instance_id(
        device_info_set: HDEVINFO,
        data: &SP_DEVINFO_DATA,
    ) -> Result<String, String> {
        let mut required_size = 0;
        let mut buffer = vec![0u16; 512];
        let ok = unsafe {
            SetupDiGetDeviceInstanceIdW(
                device_info_set,
                data,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut required_size,
            )
        };

        if ok == 0 {
            let error = unsafe { GetLastError() };
            if error != ERROR_INSUFFICIENT_BUFFER || required_size == 0 {
                return Err(format_windows_error("SetupDiGetDeviceInstanceIdW", error));
            }

            buffer.resize(required_size as usize, 0);
            let ok = unsafe {
                SetupDiGetDeviceInstanceIdW(
                    device_info_set,
                    data,
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    &mut required_size,
                )
            };
            if ok == 0 {
                return Err(last_error("SetupDiGetDeviceInstanceIdW"));
            }
        }

        Ok(decode_utf16_string_from_units(&buffer))
    }

    fn get_optional_string_property(
        device_info_set: HDEVINFO,
        data: &SP_DEVINFO_DATA,
        property_key: &DEVPROPKEY,
    ) -> Result<Option<String>, String> {
        let Some((property_type, bytes)) = get_property_bytes(
            device_info_set,
            data,
            property_key,
            "SetupDiGetDevicePropertyW",
        )?
        else {
            return Ok(None);
        };

        if property_type != DEVPROP_TYPE_STRING && property_type != DEVPROP_TYPE_STRING_INDIRECT {
            return Err(format!(
                "SetupDiGetDevicePropertyW returned unexpected string property type {property_type}"
            ));
        }

        let value = decode_utf16_string(&bytes);
        Ok((!value.is_empty()).then_some(value))
    }

    fn get_string_list_property(
        device_info_set: HDEVINFO,
        data: &SP_DEVINFO_DATA,
        property_key: &DEVPROPKEY,
    ) -> Result<Option<Vec<String>>, String> {
        let Some((property_type, bytes)) = get_property_bytes(
            device_info_set,
            data,
            property_key,
            "SetupDiGetDevicePropertyW",
        )?
        else {
            return Ok(None);
        };

        if property_type == DEVPROP_TYPE_STRING_LIST {
            return Ok(Some(decode_utf16_string_list(&bytes)));
        }
        if property_type == DEVPROP_TYPE_STRING || property_type == DEVPROP_TYPE_STRING_INDIRECT {
            let value = decode_utf16_string(&bytes);
            return Ok(Some(
                (!value.is_empty()).then_some(value).into_iter().collect(),
            ));
        }

        Err(format!(
            "SetupDiGetDevicePropertyW returned unexpected string-list property type {property_type}"
        ))
    }

    fn get_property_bytes(
        device_info_set: HDEVINFO,
        data: &SP_DEVINFO_DATA,
        property_key: &DEVPROPKEY,
        context: &str,
    ) -> Result<Option<(DEVPROPTYPE, Vec<u8>)>, String> {
        let mut property_type: DEVPROPTYPE = 0;
        let mut required_size = 0;
        let ok = unsafe {
            SetupDiGetDevicePropertyW(
                device_info_set,
                data,
                property_key,
                &mut property_type,
                null_mut(),
                0,
                &mut required_size,
                0,
            )
        };

        if ok != 0 {
            return Ok(Some((property_type, Vec::new())));
        }

        let error = unsafe { GetLastError() };
        if error == ERROR_NOT_FOUND {
            return Ok(None);
        }
        if error != ERROR_INSUFFICIENT_BUFFER {
            return Err(format_windows_error(context, error));
        }
        if required_size == 0 {
            return Ok(Some((property_type, Vec::new())));
        }

        let mut bytes = vec![0u8; required_size as usize];
        let ok = unsafe {
            SetupDiGetDevicePropertyW(
                device_info_set,
                data,
                property_key,
                &mut property_type,
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                &mut required_size,
                0,
            )
        };
        if ok == 0 {
            return Err(last_error(context));
        }
        bytes.truncate(required_size as usize);

        Ok(Some((property_type, bytes)))
    }

    fn decode_utf16_string_from_units(units: &[u16]) -> String {
        let len = units
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(units.len());
        String::from_utf16_lossy(&units[..len])
    }

    fn last_error(context: &str) -> String {
        let error = unsafe { GetLastError() };
        format_windows_error(context, error)
    }

    fn format_windows_error(context: &str, error: u32) -> String {
        format!(
            "{context} failed with Win32 error {error}: {}",
            std::io::Error::from_raw_os_error(error as i32)
        )
    }

    fn wide_null(value: &str) -> Vec<u16> {
        OsStr::new(value).encode_wide().chain(Some(0)).collect()
    }
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsAudioEndpointDirection {
    Render,
    Capture,
}

#[cfg(any(target_os = "windows", test))]
fn windows_translator_target_from_pnp_devices(
    devices: &[PnpAudioDevice],
    active_endpoint_ids: &[String],
    parent_hardware_id: &str,
    direction: WindowsAudioEndpointDirection,
    target_name: &'static str,
) -> Result<SystemAudioDevice, String> {
    let parent = devices
        .iter()
        .find(|device| pnp_device_has_hardware_id(device, parent_hardware_id))
        .ok_or_else(|| format!("缺少 Windows 虚拟音频驱动：{target_name}"))?;

    let endpoint = devices
        .iter()
        .find(|device| {
            pnp_device_class_is(device, "AudioEndpoint")
                && device
                    .parent
                    .as_deref()
                    .is_some_and(|value| windows_device_id_matches(value, &parent.device_id))
                && windows_audio_endpoint_direction(device) == Some(direction)
        })
        .ok_or_else(|| format!("未找到可用的 Windows 虚拟音频设备：{target_name}"))?;

    let id = active_endpoint_ids
        .iter()
        .find(|id| windows_endpoint_id_matches_pnp_device_id(id, &endpoint.device_id))
        .ok_or_else(|| format!("Windows 虚拟音频设备未启用：{target_name}"))?;

    Ok(SystemAudioDevice {
        id: id.clone(),
        name: target_name.into(),
    })
}

#[cfg(any(target_os = "windows", test))]
fn pnp_class_is_audio(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case("MEDIA") || class_name.eq_ignore_ascii_case("AudioEndpoint")
}

#[cfg(any(target_os = "windows", test))]
fn pnp_device_has_hardware_id(device: &PnpAudioDevice, hardware_id: &str) -> bool {
    device
        .hardware_ids
        .iter()
        .any(|actual| actual.trim().eq_ignore_ascii_case(hardware_id.trim()))
}

#[cfg(any(target_os = "windows", test))]
fn pnp_device_class_is(device: &PnpAudioDevice, class_name: &str) -> bool {
    device
        .pnp_class
        .as_deref()
        .is_some_and(|actual| actual.eq_ignore_ascii_case(class_name))
}

#[cfg(any(target_os = "windows", test))]
fn windows_device_id_matches(actual: &str, expected: &str) -> bool {
    actual.trim().eq_ignore_ascii_case(expected.trim())
}

#[cfg(any(target_os = "windows", test))]
fn windows_audio_endpoint_direction(
    device: &PnpAudioDevice,
) -> Option<WindowsAudioEndpointDirection> {
    let device_id = device.device_id.to_ascii_uppercase();
    if device_id.contains(r"\{0.0.0.") {
        Some(WindowsAudioEndpointDirection::Render)
    } else if device_id.contains(r"\{0.0.1.") {
        Some(WindowsAudioEndpointDirection::Capture)
    } else {
        None
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_endpoint_id_matches_pnp_device_id(endpoint_id: &str, pnp_device_id: &str) -> bool {
    let endpoint = normalized_windows_endpoint_id(endpoint_id);
    let pnp = normalized_windows_endpoint_id(pnp_device_id);
    !endpoint.is_empty() && endpoint == pnp
}

#[cfg(any(target_os = "windows", test))]
fn missing_original_default_role(
    defaults: &SystemAudioRoleDefaults,
    active_endpoint_ids: &[String],
) -> Option<&'static str> {
    [
        ("控制台", &defaults.console),
        ("多媒体", &defaults.multimedia),
        ("通信", &defaults.communications),
    ]
    .into_iter()
    .find_map(|(role, device)| {
        let device = device.as_ref()?;
        let exists = active_endpoint_ids
            .iter()
            .any(|active| windows_endpoint_id_matches_pnp_device_id(active, &device.id));
        (!exists).then_some(role)
    })
}

#[cfg(any(target_os = "windows", test))]
fn original_default_device_missing_message(slot: &str, role: &str) -> String {
    format!(
        "原默认{slot}设备（{role}）已不存在，恢复系统默认音频设备失败。请手动修改要使用的设备。"
    )
}

#[cfg(any(target_os = "windows", test))]
fn normalized_windows_endpoint_id(value: &str) -> String {
    let normalized = value.trim().replace('/', "\\").to_ascii_uppercase();
    let marker = r"\MMDEVAPI\";
    let endpoint = normalized
        .find(marker)
        .map(|index| &normalized[index + marker.len()..])
        .unwrap_or(&normalized);
    endpoint.trim_matches('\\').to_string()
}

#[cfg(any(target_os = "windows", test))]
fn shell_execute_succeeded(result_code: isize) -> bool {
    result_code > 32
}

#[cfg(target_os = "windows")]
fn decode_utf16_string(bytes: &[u8]) -> String {
    let units = utf16_units(bytes);
    let len = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..len])
}

#[cfg(any(target_os = "windows", test))]
fn decode_utf16_string_list(bytes: &[u8]) -> Vec<String> {
    let units = utf16_units(bytes);
    let mut values = Vec::new();
    let mut start = 0;

    for (index, unit) in units.iter().enumerate() {
        if *unit != 0 {
            continue;
        }
        if index == start {
            break;
        }
        values.push(String::from_utf16_lossy(&units[start..index]));
        start = index + 1;
    }

    values
}

#[cfg(any(target_os = "windows", test))]
fn utf16_units(bytes: &[u8]) -> Vec<u16> {
    bytes
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf16_string_list() {
        let bytes = utf16_bytes(["VBAudioVACAWDM", "ROOT\\MEDIA"]);

        assert_eq!(
            decode_utf16_string_list(&bytes),
            vec!["VBAudioVACAWDM", "ROOT\\MEDIA"]
        );
    }

    #[test]
    fn audio_pnp_class_filter_accepts_media_and_audioendpoint() {
        assert!(pnp_class_is_audio("MEDIA"));
        assert!(pnp_class_is_audio("audioendpoint"));
        assert!(!pnp_class_is_audio("SoftwareDevice"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn native_windows_pnp_query_returns_without_spawning_shells() {
        list_pnp_audio_devices().expect("native Windows PnP query should succeed");
    }

    #[test]
    fn shell_execute_result_codes_treat_values_above_32_as_success() {
        assert!(!shell_execute_succeeded(0));
        assert!(!shell_execute_succeeded(32));
        assert!(shell_execute_succeeded(33));
    }

    #[test]
    fn windows_endpoint_ids_match_pnp_audioendpoint_ids() {
        assert!(windows_endpoint_id_matches_pnp_device_id(
            "{0.0.1.00000000}.{A-CAPTURE}",
            r"SWD\MMDEVAPI\{0.0.1.00000000}.{a-capture}",
        ));
        assert!(windows_endpoint_id_matches_pnp_device_id(
            r"SWD\MMDEVAPI\{0.0.0.00000000}.{B-RENDER}",
            "{0.0.0.00000000}.{b-render}",
        ));
        assert!(!windows_endpoint_id_matches_pnp_device_id(
            "{0.0.0.00000000}.{B-RENDER}",
            r"SWD\MMDEVAPI\{0.0.1.00000000}.{B-RENDER}",
        ));
    }

    #[test]
    fn windows_translator_targets_follow_vbcable_parent_links() {
        let devices = [
            pnp_media("ROOT\\MEDIA\\0004", ["VBAudioVACAWDM"]),
            pnp_media("ROOT\\MEDIA\\0005", ["VBAudioVACBWDM"]),
            pnp_endpoint(
                r"SWD\MMDEVAPI\{0.0.1.00000000}.{A-CAPTURE}",
                "ROOT\\MEDIA\\0004",
            ),
            pnp_endpoint(
                r"SWD\MMDEVAPI\{0.0.0.00000000}.{A-RENDER}",
                "ROOT\\MEDIA\\0004",
            ),
            pnp_endpoint(
                r"SWD\MMDEVAPI\{0.0.1.00000000}.{B-CAPTURE}",
                "ROOT\\MEDIA\\0005",
            ),
            pnp_endpoint(
                r"SWD\MMDEVAPI\{0.0.0.00000000}.{B-RENDER}",
                "ROOT\\MEDIA\\0005",
            ),
        ];

        let input_target = windows_translator_target_from_pnp_devices(
            &devices,
            &["{0.0.1.00000000}.{A-CAPTURE}".to_string()],
            WINDOWS_CABLE_A_DRIVER_HARDWARE_ID,
            WindowsAudioEndpointDirection::Capture,
            WINDOWS_CABLE_A_OUTPUT_DEVICE,
        )
        .expect("resolve virtual microphone capture endpoint");
        assert_eq!(input_target.name, WINDOWS_CABLE_A_OUTPUT_DEVICE);

        let output_target = windows_translator_target_from_pnp_devices(
            &devices,
            &["{0.0.0.00000000}.{B-RENDER}".to_string()],
            WINDOWS_CABLE_B_DRIVER_HARDWARE_ID,
            WindowsAudioEndpointDirection::Render,
            WINDOWS_CABLE_B_INPUT_DEVICE,
        )
        .expect("resolve virtual speaker render endpoint");
        assert_eq!(output_target.name, WINDOWS_CABLE_B_INPUT_DEVICE);
    }

    #[test]
    fn missing_original_default_role_is_reported_before_restore() {
        let defaults = SystemAudioRoleDefaults {
            console: Some(SystemAudioDevice {
                id: "{0.0.0.00000000}.{MISSING}".into(),
                name: "Removed speakers".into(),
            }),
            multimedia: Some(SystemAudioDevice {
                id: "{0.0.0.00000000}.{ACTIVE}".into(),
                name: "Active speakers".into(),
            }),
            communications: None,
        };

        let missing =
            missing_original_default_role(&defaults, &["{0.0.0.00000000}.{ACTIVE}".to_string()])
                .expect("console device should be missing");

        assert_eq!(missing, "控制台");
        assert!(original_default_device_missing_message("扬声器", missing)
            .contains("请手动修改要使用的设备"));
    }

    fn utf16_bytes<const N: usize>(values: [&str; N]) -> Vec<u8> {
        let mut units = Vec::new();
        for value in values {
            units.extend(value.encode_utf16());
            units.push(0);
        }
        units.push(0);

        units
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    }

    fn pnp_media<const N: usize>(device_id: &str, hardware_ids: [&str; N]) -> PnpAudioDevice {
        PnpAudioDevice {
            device_id: device_id.into(),
            pnp_class: Some("MEDIA".into()),
            hardware_ids: hardware_ids.into_iter().map(str::to_string).collect(),
            parent: None,
        }
    }

    fn pnp_endpoint(device_id: &str, parent: &str) -> PnpAudioDevice {
        PnpAudioDevice {
            device_id: device_id.into(),
            pnp_class: Some("AudioEndpoint".into()),
            hardware_ids: Vec::new(),
            parent: Some(parent.into()),
        }
    }
}
