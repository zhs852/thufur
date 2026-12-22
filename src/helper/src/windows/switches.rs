use std::{
    collections::{HashMap, HashSet},
    io,
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows::{
    Win32::System::{
        Com::{
            CLSCTX_INPROC_SERVER, CoCreateInstance, CoSetProxyBlanket, EOAC_NONE,
            RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
        },
        Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE},
        Variant::VARIANT,
        Wmi::{
            IEnumWbemClassObject, ISWbemObjectPath, IWbemClassObject, IWbemLocator, IWbemServices,
            SWbemObjectPath, WBEM_E_INVALID_NAMESPACE, WBEM_FLAG_CONNECT_USE_MAX_WAIT,
            WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_S_TIMEDOUT, WbemLocator,
        },
    },
    core::{BSTR, PCWSTR, w},
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetBestRoute, GetIfEntry2, MIB_IF_ROW2, MIB_IPFORWARDROW,
};

pub(super) const DISCOVERY: Duration = Duration::from_secs(120);

fn connect() -> io::Result<IWbemServices> {
    // SAFETY: The local WMI proxy stays in this apartment and uses the caller's credentials.
    unsafe {
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
        let empty = BSTR::new();
        let service = locator
            .ConnectServer(
                &BSTR::from(r"ROOT\virtualization\v2"),
                &empty,
                &empty,
                &empty,
                WBEM_FLAG_CONNECT_USE_MAX_WAIT.0,
                &empty,
                None,
            )
            .map_err(|error| {
                if error.code().0 == WBEM_E_INVALID_NAMESPACE.0 {
                    io::Error::other("Network bridging requires Hyper-V.")
                } else {
                    error.into()
                }
            })?;
        CoSetProxyBlanket(
            &service,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            None,
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )?;
        Ok(service)
    }
}

fn query(service: &IWbemServices, wql: &str) -> io::Result<IEnumWbemClassObject> {
    let flags = WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY;
    // SAFETY: The enumerator stays in the service's apartment.
    Ok(unsafe { service.ExecQuery(&BSTR::from("WQL"), &BSTR::from(wql), flags, None)? })
}

fn next(rows: &IEnumWbemClassObject, deadline: Instant) -> io::Result<Option<IWbemClassObject>> {
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    let mut row = [None];
    // SAFETY: Next writes at most one owned object to the supplied slot.
    let hr = unsafe { rows.Next(timeout as i32, &mut row, &mut 0) };
    hr.ok()?;
    if hr.0 == WBEM_S_TIMEDOUT.0 {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Timed out listing Hyper-V switches.",
        ));
    }
    Ok(row[0].take())
}

fn property(object: &IWbemClassObject, field: PCWSTR) -> io::Result<String> {
    let mut value = VARIANT::default();
    // SAFETY: All property names are static strings and the variant owns the result.
    unsafe { object.Get(field, 0, &mut value, None, None)? };
    Ok(BSTR::try_from(&value)?.to_string())
}

fn key(path: &ISWbemObjectPath, name: &str) -> io::Result<String> {
    // SAFETY: The path owns its parsed keys and the variant owns the returned value.
    let value = unsafe { path.Keys()?.Item(&BSTR::from(name), 0)?.Value()? };
    Ok(BSTR::try_from(&value)?.to_string())
}

fn default_port() -> Option<String> {
    let mut route = MIB_IPFORWARDROW::default();
    let mut adapter = MIB_IF_ROW2::default();
    // SAFETY: Both rows have storage for the full result. A zero LUID selects by index.
    unsafe {
        if GetBestRoute(0, 0, &mut route) != 0 || route.dwForwardMask != 0 {
            return None;
        }
        adapter.InterfaceIndex = route.dwForwardIfIndex;
        if GetIfEntry2(&mut adapter) != 0 {
            return None;
        }
    }
    let id = adapter.InterfaceGuid;
    let id = Uuid::from_fields(id.data1, id.data2, id.data3, &id.data4);
    Some(format!("Microsoft:{{{id:X}}}"))
}

fn external(timeout: Duration) -> io::Result<Vec<(String, Uuid)>> {
    super::with_com(|| {
        let deadline = Instant::now() + timeout;
        let service = connect()?;
        let ports = query(
            &service,
            "SELECT Antecedent, Dependent FROM Msvm_EthernetDeviceSAPImplementation",
        )?;
        let links = query(
            &service,
            "SELECT Antecedent, Dependent FROM Msvm_ActiveConnection",
        )?;
        let switches = query(
            &service,
            "SELECT Name, ElementName FROM Msvm_VirtualEthernetSwitch",
        )?;

        // Both associations refer to the adapter's LAN endpoint as Dependent.
        let mut peers = HashMap::new();
        while let Some(link) = next(&links, deadline)? {
            peers.insert(
                property(&link, w!("Dependent"))?,
                property(&link, w!("Antecedent"))?,
            );
        }
        let route = default_port();
        let mut preferred = None;
        let mut ids = HashSet::new();
        // SAFETY: The parser stays in this apartment and copies each WMI path.
        let path: ISWbemObjectPath =
            unsafe { CoCreateInstance(&SWbemObjectPath, None, CLSCTX_INPROC_SERVER)? };
        while let Some(port) = next(&ports, deadline)? {
            let Some(peer) = peers.get(&property(&port, w!("Dependent"))?) else {
                continue;
            };
            // SAFETY: Both references are owned strings from the local WMI provider.
            let class = unsafe {
                path.SetPath(&BSTR::from(property(&port, w!("Antecedent"))?))?;
                path.Class()?
            };
            let external = match class.to_string().as_str() {
                "Msvm_ExternalEthernetPort" => true,
                "Msvm_InternalEthernetPort" if route.as_ref() == Some(&key(&path, "DeviceID")?) => {
                    false
                }
                _ => continue,
            };
            // SAFETY: SetPath copies the supplied reference.
            unsafe { path.SetPath(&BSTR::from(peer))? };
            let id = Uuid::parse_str(&key(&path, "SystemName")?).map_err(io::Error::other)?;
            if external {
                ids.insert(id);
            } else {
                preferred = Some(id);
            }
        }

        // The host network can keep its old name after the switch is renamed.
        let mut list = Vec::new();
        while let Some(switch) = next(&switches, deadline)? {
            let id = Uuid::parse_str(&property(&switch, w!("Name"))?).map_err(io::Error::other)?;
            if ids.contains(&id) {
                list.push((property(&switch, w!("ElementName"))?, id));
            }
        }
        list.sort();
        if let Some(default) = preferred
            && let Some(i) = list.iter().position(|item| item.1 == default)
        {
            list[..=i].rotate_right(1);
        }
        Ok(list)
    })
}

pub fn interfaces() -> io::Result<Vec<String>> {
    Ok(external(Duration::from_secs(5))?
        .into_iter()
        .map(|(name, _)| name)
        .collect())
}

pub(super) fn select(name: Option<&str>) -> io::Result<Uuid> {
    let list = external(DISCOVERY)?;
    let Some(name) = name else {
        return list.first().map(|x| x.1).ok_or_else(|| {
            io::Error::other(
                "No external Hyper-V switch is available. Create one in Hyper-V Manager.",
            )
        });
    };
    let mut matches = list.iter().filter(|(n, _)| n == name);
    match (matches.next(), matches.next()) {
        (Some((_, id)), None) => Ok(*id),
        (None, _) => Err(io::Error::other(format!(
            "No external Hyper-V switch named {name}."
        ))),
        _ => Err(io::Error::other(format!(
            "More than one external Hyper-V switch is named {name}."
        ))),
    }
}
