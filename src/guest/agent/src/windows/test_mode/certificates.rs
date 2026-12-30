use super::super::system::{check, wide};
use std::{
    io::Read,
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_FIND_SHA1_HASH, CERT_SHA1_HASH_PROP_ID, CERT_STORE_ADD_REPLACE_EXISTING,
    CERT_STORE_PROV_SYSTEM_W, CERT_SYSTEM_STORE_LOCAL_MACHINE, CRYPT_INTEGER_BLOB,
    CertAddEncodedCertificateToStore, CertCloseStore, CertDeleteCertificateFromStore,
    CertFindCertificateInStore, CertFreeCertificateContext, CertGetCertificateContextProperty,
    CertOpenStore, HCERTSTORE, X509_ASN_ENCODING,
};

/// The stores that trust the certificate, to load the drivers and to
/// install them without asking.
const STORES: [&str; 2] = ["Root", "TrustedPublisher"];

pub(super) fn trust(path: &Path) -> Result<String, String> {
    let mut der = Vec::new();
    std::fs::File::open(path)
        .and_then(|mut file| file.read_to_end(&mut der))
        .map_err(|error| error.to_string())?;
    let mut thumbprint = String::new();
    for name in STORES {
        thumbprint = Store::open(name)?.add(&der)?;
    }
    Ok(thumbprint)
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

    fn add(&self, der: &[u8]) -> Result<String, String> {
        let mut context: *mut CERT_CONTEXT = null_mut();
        // SAFETY: An open store and a buffer of the length given; the
        // context returned is freed below.
        check(unsafe {
            CertAddEncodedCertificateToStore(
                self.0,
                X509_ASN_ENCODING,
                der.as_ptr(),
                der.len() as u32,
                CERT_STORE_ADD_REPLACE_EXISTING,
                &mut context,
            )
        })
        .map_err(|error| error.to_string())?;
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
        check(read).map_err(|error| error.to_string())?;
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
