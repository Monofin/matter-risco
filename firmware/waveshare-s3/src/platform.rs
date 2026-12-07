use async_trait::async_trait;
use esp_idf_svc::sys;
use esp_idf_svc::{mdns::EspMdns, nvs::EspDefaultNvs};
use hap_ip::{
    error::HapError,
    mdns::{HapServiceRecord, MdnsAdvertiser},
    pairing::PairingBlob,
};
use std::{collections::BTreeSet, ffi::CString, fmt, ptr, sync::Mutex};

pub struct Pairings(pub Mutex<EspDefaultNvs>);
impl fmt::Debug for Pairings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NVS HomeKit pairings")
    }
}
fn storage_error(_: impl fmt::Debug) -> HapError {
    HapError::PairingStore("NVS operation failed".into())
}
impl PairingBlob for Pairings {
    fn load(&self) -> Result<Option<Vec<u8>>, HapError> {
        let nvs = self.0.lock().map_err(storage_error)?;
        let Some(size) = nvs.blob_len("pairings").map_err(storage_error)? else {
            return Ok(None);
        };
        let mut data = vec![0; size];
        nvs.get_blob("pairings", &mut data)
            .map_err(storage_error)?
            .ok_or_else(|| storage_error(()))?;
        Ok(Some(data))
    }
    fn save(&self, bytes: &[u8]) -> Result<(), HapError> {
        self.0
            .lock()
            .map_err(storage_error)?
            .set_blob("pairings", bytes)
            .map_err(storage_error)
    }
}
pub struct Advertiser {
    mdns: Mutex<(EspMdns, BTreeSet<String>)>,
}
impl Advertiser {
    pub fn new(mdns: EspMdns) -> Self {
        Self {
            mdns: Mutex::new((mdns, BTreeSet::new())),
        }
    }
}
fn mdns_error(_: impl fmt::Debug) -> HapError {
    HapError::MdnsError("Ethernet mDNS operation failed".into())
}
#[async_trait]
impl MdnsAdvertiser for Advertiser {
    async fn advertise(&self, r: &HapServiceRecord) -> Result<(), HapError> {
        let mut entry = self.mdns.lock().map_err(mdns_error)?;
        let values = r.txt_records();
        let txt: Vec<_> = values
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        if entry.1.contains(&r.instance_name) {
            // The high-level TXT setter selects by service type alone.
            let name = CString::new(r.instance_name.as_str()).map_err(mdns_error)?;
            let strings = txt
                .iter()
                .map(|(k, v)| Ok((CString::new(*k)?, CString::new(*v)?)))
                .collect::<Result<Vec<_>, std::ffi::NulError>>()
                .map_err(mdns_error)?;
            let mut items: Vec<_> = strings
                .iter()
                .map(|(k, v)| sys::mdns_txt_item_t {
                    key: k.as_ptr(),
                    value: v.as_ptr(),
                })
                .collect();
            let count = items.len().try_into().map_err(mdns_error)?;
            // IDF copies the items before returning. A null host selects this appliance.
            sys::esp!(unsafe {
                sys::mdns_service_txt_set_for_host(
                    name.as_ptr(),
                    c"_hap".as_ptr(),
                    c"_tcp".as_ptr(),
                    ptr::null(),
                    items.as_mut_ptr(),
                    count,
                )
            })
            .map_err(mdns_error)?;
        } else {
            entry
                .0
                .add_service(Some(&r.instance_name), "_hap", "_tcp", r.port, &txt)
                .map_err(mdns_error)?;
            entry.1.insert(r.instance_name.clone());
        }
        Ok(())
    }
    async fn retract(&self, instance: &str) -> Result<(), HapError> {
        let mut entry = self.mdns.lock().map_err(mdns_error)?;
        if entry.1.contains(instance) {
            let name = CString::new(instance).map_err(mdns_error)?;
            sys::esp!(unsafe {
                sys::mdns_service_remove_for_host(
                    name.as_ptr(),
                    c"_hap".as_ptr(),
                    c"_tcp".as_ptr(),
                    ptr::null(),
                )
            })
            .map_err(mdns_error)?;
            entry.1.remove(instance);
        }
        Ok(())
    }
}
