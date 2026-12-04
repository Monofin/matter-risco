//! Advertise the Matter services on the same Ethernet mDNS daemon as HomeKit.
//! Each registration owns only its instance; the daemon copies strings on add.
use esp_idf_svc::sys;
use rs_matter_espidf::matter::{
    crypto::Crypto,
    error::{Error, ErrorCode},
    stack::{mdns::Mdns, net::NetStack},
    transport::network::MatterLocalService,
    Matter,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    net::{Ipv4Addr, Ipv6Addr},
    ptr,
};

struct Registration {
    instance: CString,
    kind: CString,
    proto: CString,
    installed: bool,
}
impl Registration {
    fn start(node: &Matter<'_>, service: &MatterLocalService) -> Result<Self, Error> {
        let mut buf = [0; 512];
        let (r, _) = service.service(node, &mut buf)?;
        let text = |s: &str| CString::new(s).map_err(|_| ErrorCode::MdnsError);
        let mut registration = Self {
            installed: false,
            instance: text(r.name)?,
            kind: text(r.service)?,
            proto: text(r.protocol)?,
        };
        let items = r
            .txt_kvs
            .map(|(k, v)| Ok((text(k)?, text(v)?)))
            .collect::<Result<Vec<_>, Error>>()?;
        let mut txt: Vec<_> = items
            .iter()
            .map(|(k, v)| sys::mdns_txt_item_t {
                key: k.as_ptr(),
                value: v.as_ptr(),
            })
            .collect();
        let a = &registration;
        // Registration uses the live local hostname and copies TXT before returning.
        let result = unsafe {
            sys::mdns_service_add_for_host(
                a.instance.as_ptr(),
                a.kind.as_ptr(),
                a.proto.as_ptr(),
                ptr::null(),
                r.port,
                txt.as_mut_ptr(),
                txt.len(),
            )
        };
        if result != 0 {
            return Err(ErrorCode::MdnsError.into());
        }
        registration.installed = true;
        let a = &registration;
        for sub in r.service_subtypes {
            let sub = text(sub)?;
            if unsafe {
                sys::mdns_service_subtype_add_for_host(
                    a.instance.as_ptr(),
                    a.kind.as_ptr(),
                    a.proto.as_ptr(),
                    ptr::null(),
                    sub.as_ptr(),
                )
            } != 0
            {
                return Err(ErrorCode::MdnsError.into());
            }
        }
        Ok(registration)
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        if !self.installed {
            return;
        }
        unsafe {
            sys::mdns_service_remove_for_host(
                self.instance.as_ptr(),
                self.kind.as_ptr(),
                self.proto.as_ptr(),
                ptr::null(),
            );
        }
    }
}
pub struct Discovery;
impl Mdns for Discovery {
    async fn run<C: Crypto, S: NetStack>(
        &mut self,
        node: &Matter<'_>,
        _: &C,
        _: &S,
        _: &[u8],
        _: Ipv4Addr,
        _: &[Ipv6Addr],
        _: u32,
    ) -> Result<(), Error> {
        let mut published = HashMap::new();
        loop {
            let mut wanted = HashSet::new();
            node.mdns_services(|service| {
                wanted.insert(service);
                Ok(())
            })?;
            published.retain(|k, _| wanted.contains(k));
            for service in wanted {
                if let std::collections::hash_map::Entry::Vacant(e) = published.entry(service) {
                    let reg = Registration::start(node, e.key())?;
                    e.insert(reg);
                }
            }
            node.transport().wait_mdns().await;
        }
    }
}
