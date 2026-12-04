use windows_api::{
    core::{factory, HSTRING},
    Security::Credentials::UI::{UserConsentVerificationResult as Verification, UserConsentVerifier},
    Win32::{Foundation::HWND, System::WinRT::{
        IUserConsentVerifierInterop, RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
    }},
};

// Called on a blocking worker. The native prompt belongs to the actual desktop
// window. Only Windows' Verified result authorizes a local credential change.
pub fn confirm(window: isize) -> Result<(), String> {
    let initialized = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    if let Err(error) = &initialized {
        if error.code().0 as u32 != 0x80010106 {
            return Err(format!("Не удалось открыть Windows Hello ({error})"));
        }
    }
    let request = || -> windows_api::core::Result<Verification> {
        let verifier = factory::<UserConsentVerifier, IUserConsentVerifierInterop>()?;
        let message = HSTRING::from("Подтвердите смену общего пароля локальной диагностики Atlas на этом компьютере.");
        let operation: windows_future::IAsyncOperation<Verification> =
            unsafe { verifier.RequestVerificationForWindowAsync(HWND(window as _), &message)? };
        operation.join()
    };
    let result = request();
    if initialized.is_ok() { unsafe { RoUninitialize() }; }
    match result {
        Ok(Verification::Verified) => Ok(()),
        Ok(Verification::Canceled) => Err("Подтверждение отменено. Сохранён прежний пароль.".into()),
        Ok(Verification::NotConfiguredForUser | Verification::DeviceNotPresent) =>
            Err("Для восстановления настройте PIN-код Windows Hello в параметрах входа Windows.".into()),
        Ok(Verification::DisabledByPolicy) => Err("Windows Hello отключена политикой этого компьютера.".into()),
        Ok(_) => Err("Windows не подтвердила личность. Повторите проверку позднее.".into()),
        Err(error) => Err(format!("Проверка Windows Hello недоступна ({error}). Сохранён прежний пароль.")),
    }
}
