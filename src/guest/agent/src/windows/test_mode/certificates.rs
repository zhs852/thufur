use super::super::system::{self, Value, check, wide};
use std::{
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::CRYPT_E_EXISTS,
    Security::Cryptography::{
        CERT_CONTEXT, CERT_FIND_SHA1_HASH, CERT_SHA1_HASH_PROP_ID, CERT_STORE_ADD_NEW,
        CERT_STORE_ADD_REPLACE_EXISTING, CERT_STORE_PROV_SYSTEM_W, CERT_SYSTEM_STORE_LOCAL_MACHINE,
        CRYPT_INTEGER_BLOB, CertAddEncodedCertificateToStore, CertCloseStore,
        CertDeleteCertificateFromStore, CertFindCertificateInStore, CertFreeCertificateContext,
        CertGetCertificateContextProperty, CertOpenStore, HCERTSTORE, X509_ASN_ENCODING,
    },
};

/// The stores that trust the certificate, to load the drivers and to
/// install them without asking.
const STORES: [&str; 2] = ["Root", "TrustedPublisher"];

pub(super) fn trust(path: &Path) -> Result<String, String> {
    let der = std::fs::read(path).map_err(|error| error.to_string())?;
    let mut thumbprint = String::new();
    for name in STORES {
        thumbprint = Store::open(name)?
            .add(&der, CERT_STORE_ADD_REPLACE_EXISTING)
            .map_err(|e| e.to_string())?;
    }
    Ok(thumbprint)
}

// A package without drivers needs only leaf trust. Never remove a pre-existing certificate.
pub(in crate::windows) fn package_certificate(path: Option<&Path>) -> Result<(), String> {
    const KEY: &str = r"SOFTWARE\Thufur\Guest Tools\Notifications";
    let old = system::get(KEY, "Certificate").and_then(|mut v| v.pop());
    if old.is_none() && path.is_none() {
        return Ok(());
    }
    let store = Store::open("TrustedPeople")?;
    if let Some(hash) = old {
        store.remove(&hash);
        system::delete(KEY).map_err(|e| e.to_string())?;
    }
    if let Some(path) = path {
        let der = std::fs::read(path).map_err(|e| e.to_string())?;
        let hash = match store.add(&der, CERT_STORE_ADD_NEW) {
            Ok(hash) => hash,
            Err(e) if e.raw_os_error() == Some(CRYPT_E_EXISTS) => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        if let Err(e) = system::set(KEY, "Certificate", Value::Text(&hash)) {
            store.remove(&hash);
            return Err(e.to_string());
        }
    }
    Ok(())
}

pub(super) fn distrust(thumbprint: &str) -> Result<(), String> {
    for name in STORES {
        Store::open(name)?.remove(thumbprint);
    }
    Ok(())
}

struct Store(HCERTSTORE);

impl Store {
    fn open(name: &str) -> Result<Self, String> {
        let name = wide(name);
        // SAFETY: The system store provider takes a terminated wide name.
        let store = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                0,
                0,
                CERT_SYSTEM_STORE_LOCAL_MACHINE,
                name.as_ptr().cast(),
            )
        };
        match store.is_null() {
            true => Err(std::io::Error::last_os_error().to_string()),
            false => Ok(Self(store)),
        }
    }

    fn add(&self, der: &[u8], disposition: u32) -> std::io::Result<String> {
        let mut context: *mut CERT_CONTEXT = null_mut();
        // SAFETY: An open store and a buffer of the length given; the
        // context returned is freed below.
        check(unsafe {
            CertAddEncodedCertificateToStore(
                self.0,
                X509_ASN_ENCODING,
                der.as_ptr(),
                der.len() as u32,
                disposition,
                &mut context,
            )
        })?;
        let mut hash = [0u8; 20];
        let mut size = hash.len() as u32;
        // SAFETY: A live context and a buffer of the size given.
        let read = unsafe {
            CertGetCertificateContextProperty(
                context,
                CERT_SHA1_HASH_PROP_ID,
                hash.as_mut_ptr().cast(),
                &mut size,
            )
        };
        // SAFETY: The context the add returned, freed once.
        unsafe { CertFreeCertificateContext(context) };
        check(read)?;
        Ok(hash.iter().map(|byte| format!("{byte:02X}")).collect())
    }

    fn remove(&self, thumbprint: &str) {
        let Some(mut hash) = (0..thumbprint.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(thumbprint.get(at..at + 2)?, 16).ok())
            .collect::<Option<Vec<u8>>>()
        else {
            return;
        };
        let blob = CRYPT_INTEGER_BLOB {
            cbData: hash.len() as u32,
            pbData: hash.as_mut_ptr(),
        };
        loop {
            // SAFETY: An open store and a hash blob that outlives the call.
            let context = unsafe {
                CertFindCertificateInStore(
                    self.0,
                    X509_ASN_ENCODING,
                    0,
                    CERT_FIND_SHA1_HASH,
                    (&raw const blob).cast(),
                    null(),
                )
            };
            if context.is_null() {
                return;
            }
            // SAFETY: The context found, which the deletion frees.
            unsafe { CertDeleteCertificateFromStore(context) };
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: Closed once.
        unsafe { CertCloseStore(self.0, 0) };
    }
}
