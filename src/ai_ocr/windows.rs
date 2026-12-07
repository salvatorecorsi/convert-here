//! The API key never enters the preferences file, command line or error messages.
//! Only the fixed OpenAI endpoint can receive a page, even on an HTTP redirect.
use super::{MAX_RESPONSE, valid_key};
use crate::{engine::cancelled, i18n::tr};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    ptr,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_NOT_FOUND, GetLastError},
    Networking::WinHttp::*,
    Security::Credentials::*,
};

const TARGET: &str = "ConvertHere/OpenAI/Responses";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn vault_error() -> &'static str {
    tr(
        "Impossibile accedere a Gestione credenziali di Windows.",
        "Unable to access Windows Credential Manager.",
    )
}

fn missing_key() -> &'static str {
    tr(
        "Salva una chiave API OpenAI valida nelle impostazioni.",
        "Save a valid OpenAI API key in Settings.",
    )
}

struct Credential(*mut CREDENTIALW);

impl Credential {
    fn read(target: &str) -> Result<Option<Self>> {
        let target = wide(target);
        let mut value = ptr::null_mut();
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut value) } == 0 {
            ensure!(unsafe { GetLastError() } == ERROR_NOT_FOUND, vault_error());
            return Ok(None);
        }
        ensure!(!value.is_null(), vault_error());
        Ok(Some(Self(value)))
    }

    fn key(&self) -> Result<&str> {
        // CredReadW owns this buffer until CredFree. Never trust stored text as
        // an HTTP header without validating it again, even after a UI check.
        let data = unsafe { &*self.0 };
        ensure!(
            !data.CredentialBlob.is_null()
                && (1..=CRED_MAX_CREDENTIAL_BLOB_SIZE).contains(&data.CredentialBlobSize),
            missing_key()
        );
        let bytes = unsafe {
            std::slice::from_raw_parts(data.CredentialBlob, data.CredentialBlobSize as usize)
        };
        std::str::from_utf8(bytes)
            .ok()
            .filter(|key| valid_key(key))
            .context(missing_key())
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        unsafe {
            let data = &*self.0;
            if !data.CredentialBlob.is_null() {
                for i in 0..data.CredentialBlobSize as usize {
                    data.CredentialBlob.add(i).write_volatile(0);
                }
            }
            CredFree(self.0.cast());
        }
    }
}

fn write(target: &str, key: &str) -> Result<()> {
    ensure!(
        valid_key(key) && key.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize,
        missing_key()
    );
    let mut target = wide(target);
    let mut user = wide("OpenAI");
    let data = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        UserName: user.as_mut_ptr(),
        // CredWriteW copies the input bytes and does not modify them.
        CredentialBlob: key.as_ptr().cast_mut(),
        CredentialBlobSize: key.len() as u32,
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    ensure!(unsafe { CredWriteW(&data, 0) } != 0, vault_error());
    Ok(())
}

fn remove(target: &str) -> Result<()> {
    let target = wide(target);
    ensure!(
        unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0
            || unsafe { GetLastError() } == ERROR_NOT_FOUND,
        vault_error()
    );
    Ok(())
}

pub(super) fn has_key() -> Result<bool> {
    Ok(Credential::read(TARGET)?.is_some())
}

pub(super) fn save_key(key: &str) -> Result<()> {
    write(TARGET, key)
}

pub(super) fn delete_key() -> Result<()> {
    remove(TARGET)
}

fn connection_error() -> &'static str {
    tr(
        "Connessione a OpenAI interrotta o scaduta. Controlla la rete e riprova.",
        "The connection to OpenAI failed or timed out. Check your network and try again.",
    )
}

struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self> {
        ensure!(!raw.is_null(), connection_error());
        Ok(Self(raw))
    }

    fn option(&self, name: u32, value: u32) -> Result<()> {
        ensure!(
            unsafe { WinHttpSetOption(self.0, name, ptr::from_ref(&value).cast(), 4) } != 0,
            connection_error()
        );
        Ok(())
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn check_status(status: u32) -> Result<()> {
    // An upstream error body can include parts of the supplied key or input.
    let message = match status {
        200 => return Ok(()),
        401 => tr(
            "OpenAI ha rifiutato la chiave API. Sostituiscila nelle impostazioni.",
            "OpenAI rejected the API key. Replace it in Settings.",
        ),
        403 | 404 => tr(
            "Controlla che il tuo progetto OpenAI abbia accesso al modello selezionato.",
            "Check that your OpenAI project can access the selected model.",
        ),
        429 => tr(
            "Limite API OpenAI raggiunto. Controlla il credito e i limiti del progetto.",
            "OpenAI API limit reached. Check your project’s credit and rate limits.",
        ),
        500..=599 => tr(
            "OpenAI non è disponibile. Riprova più tardi.",
            "OpenAI is unavailable. Try again later.",
        ),
        _ => tr(
            "OpenAI non ha accettato la richiesta.",
            "OpenAI did not accept the request.",
        ),
    };
    anyhow::bail!("{message} (HTTP {status})")
}

pub(super) fn post(body: &[u8], cancel: &AtomicBool) -> Result<Vec<u8>> {
    cancelled(cancel)?;
    let length = u32::try_from(body.len()).context(connection_error())?;
    let started = Instant::now();
    let check = || -> Result<()> {
        cancelled(cancel)?;
        ensure!(
            started.elapsed() < Duration::from_secs(120),
            connection_error()
        );
        Ok(())
    };
    // Synchronous handles are confined to the editor worker. Every blocking
    // phase has a timeout, and slow, fragmented responses have an overall cap.
    let session = Handle::new(unsafe {
        WinHttpOpen(
            wide("ConvertHere").as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        )
    })?;
    session
        .option(
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
        )
        .or_else(|_| {
            session.option(
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2,
            )
        })?;
    ensure!(
        unsafe { WinHttpSetTimeouts(session.0, 10_000, 10_000, 30_000, 90_000) } != 0,
        connection_error()
    );
    let connection =
        Handle::new(unsafe { WinHttpConnect(session.0, wide("api.openai.com").as_ptr(), 443, 0) })?;
    let request = Handle::new(unsafe {
        WinHttpOpenRequest(
            connection.0,
            wide("POST").as_ptr(),
            wide("/v1/responses").as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    })?;
    request.option(
        WINHTTP_OPTION_DISABLE_FEATURE,
        WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION,
    )?;
    check()?;
    let credential = Credential::read(TARGET)?.context(missing_key())?;
    let key = credential.key()?;
    const PREFIX: &str = "Content-Type: application/json\r\nAuthorization: Bearer ";
    let mut headers = Vec::with_capacity(PREFIX.len() + key.len() + 2);
    headers.extend(PREFIX.encode_utf16());
    headers.extend(key.encode_utf16());
    headers.extend("\r\n".encode_utf16());
    drop(credential);
    let sent = unsafe {
        WinHttpSendRequest(
            request.0,
            headers.as_ptr(),
            headers.len() as u32,
            body.as_ptr().cast(),
            length,
            length,
            0,
        )
    };
    for unit in &mut headers {
        unsafe { ptr::write_volatile(unit, 0) };
    }
    check()?;
    ensure!(sent != 0, connection_error());
    let received = unsafe { WinHttpReceiveResponse(request.0, ptr::null_mut()) };
    check()?;
    ensure!(received != 0, connection_error());
    let mut status = 0u32;
    let mut size = size_of::<u32>() as u32;
    ensure!(
        unsafe {
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                ptr::null(),
                ptr::from_mut(&mut status).cast(),
                &mut size,
                ptr::null_mut(),
            )
        } != 0,
        connection_error()
    );
    check_status(status)?;
    let mut result = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let mut count = 0;
        let success = unsafe {
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut count,
            )
        };
        check()?;
        ensure!(success != 0, connection_error());
        if count == 0 {
            return Ok(result);
        }
        ensure!(
            result.len() + count as usize <= MAX_RESPONSE,
            tr(
                "Risposta OpenAI troppo lunga.",
                "OpenAI response too large."
            )
        );
        result.extend_from_slice(&chunk[..count as usize]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_precedes_access_to_credentials_and_network() {
        assert!(post(b"{}", &AtomicBool::new(true)).is_err());
    }

    #[test]
    fn rejects_redirects_and_unsuccessful_statuses() {
        assert!(check_status(200).is_ok());
        for status in [301, 307, 308, 400, 401, 403, 404, 429, 500] {
            assert!(check_status(status).is_err());
        }
    }

    #[test]
    #[ignore = "writes and removes an isolated dummy Windows credential"]
    fn isolated_credential_roundtrip() -> Result<()> {
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = remove(&self.0);
            }
        }
        let nonce = tempfile::tempdir()?;
        let name = format!("ConvertHere/Test/{}", nonce.path().display());
        ensure!(Credential::read(&name)?.is_none());
        let target = Cleanup(name);
        let key = "sk-dummy-test-credential-0123456789abcdefghijklmnopqrst";
        write(&target.0, key)?;
        let stored = Credential::read(&target.0)?.context("missing test credential")?;
        ensure!(stored.key()? == key);
        remove(&target.0)?;
        ensure!(Credential::read(&target.0)?.is_none());
        Ok(())
    }
}
