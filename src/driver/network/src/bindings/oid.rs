use super::{Adapter, adapter, filter, header, raw::*, status_ok};
use crate::device::{self, Device};
use core::{mem::zeroed, ptr, sync::atomic::Ordering};

static SUPPORTED: [NDIS_OID; 13] = [
    OID_GEN_CURRENT_PACKET_FILTER,
    OID_GEN_CURRENT_LOOKAHEAD,
    OID_GEN_STATISTICS,
    OID_GEN_INTERRUPT_MODERATION,
    OID_GEN_VENDOR_ID,
    OID_GEN_VENDOR_DESCRIPTION,
    OID_GEN_VENDOR_DRIVER_VERSION,
    OID_802_3_PERMANENT_ADDRESS,
    OID_802_3_CURRENT_ADDRESS,
    OID_802_3_MULTICAST_LIST,
    OID_802_3_MAXIMUM_LIST_SIZE,
    OID_TCP_OFFLOAD_PARAMETERS,
    OID_OFFLOAD_ENCAPSULATION,
];
const MULTICAST: u32 = 32;
const QUERY: NDIS_REQUEST_TYPE = _NDIS_REQUEST_TYPE_NdisRequestQueryInformation;
const STATISTICS: NDIS_REQUEST_TYPE = _NDIS_REQUEST_TYPE_NdisRequestQueryStatistics;
const SET: NDIS_REQUEST_TYPE = _NDIS_REQUEST_TYPE_NdisRequestSetInformation;
const PACKET_FILTERS: u32 = NDIS_PACKET_TYPE_DIRECTED
    | NDIS_PACKET_TYPE_MULTICAST
    | NDIS_PACKET_TYPE_ALL_MULTICAST
    | NDIS_PACKET_TYPE_BROADCAST
    | NDIS_PACKET_TYPE_PROMISCUOUS;
/// The largest segmentation offload, inside one bounce buffer.
const LARGE_SEND: u32 = 61440;

/// TX checksum and LSOv2 only; the device does not verify RX checksums.
fn offload() -> NDIS_OFFLOAD {
    // SAFETY: NDIS_OFFLOAD is plain data, valid when zeroed.
    let mut offload: NDIS_OFFLOAD = unsafe { zeroed() };
    offload.Header = header(
        NDIS_OBJECT_TYPE_OFFLOAD,
        THUFUR_OFFLOAD_REVISION,
        THUFUR_OFFLOAD_SIZE,
    );
    let checksum = &mut offload.Checksum;
    checksum.IPv4Transmit.Encapsulation = NDIS_ENCAPSULATION_IEEE_802_3;
    checksum
        .IPv4Transmit
        .set_IpOptionsSupported(NDIS_OFFLOAD_SUPPORTED);
    checksum
        .IPv4Transmit
        .set_TcpOptionsSupported(NDIS_OFFLOAD_SUPPORTED);
    checksum
        .IPv4Transmit
        .set_TcpChecksum(NDIS_OFFLOAD_SUPPORTED);
    checksum
        .IPv4Transmit
        .set_UdpChecksum(NDIS_OFFLOAD_SUPPORTED);
    checksum.IPv6Transmit.Encapsulation = NDIS_ENCAPSULATION_IEEE_802_3;
    checksum
        .IPv6Transmit
        .set_TcpOptionsSupported(NDIS_OFFLOAD_SUPPORTED);
    checksum
        .IPv6Transmit
        .set_TcpChecksum(NDIS_OFFLOAD_SUPPORTED);
    checksum
        .IPv6Transmit
        .set_UdpChecksum(NDIS_OFFLOAD_SUPPORTED);
    let large = &mut offload.LsoV2;
    large.IPv4.Encapsulation = NDIS_ENCAPSULATION_IEEE_802_3;
    large.IPv4.MaxOffLoadSize = LARGE_SEND;
    large.IPv4.MinSegmentCount = 2;
    large.IPv6.Encapsulation = NDIS_ENCAPSULATION_IEEE_802_3;
    large.IPv6.MaxOffLoadSize = LARGE_SEND;
    large.IPv6.MinSegmentCount = 2;
    large.IPv6.set_TcpOptionsSupported(NDIS_OFFLOAD_SUPPORTED);
    offload
}

/// # Safety
/// `adapter` is started, and the caller runs at or below dispatch level.
pub unsafe fn indicate_link(adapter: &Adapter) {
    // SAFETY: Zeroed indications are valid, and NDIS reads the state during
    // the call.
    unsafe {
        let (up, megabits) = adapter.command(Device::link);
        let mut state: NDIS_LINK_STATE = zeroed();
        state.Header = header(
            NDIS_OBJECT_TYPE_DEFAULT,
            THUFUR_LINK_STATE_REVISION,
            THUFUR_LINK_STATE_SIZE,
        );
        state.MediaConnectState = connect_state(up);
        if up {
            state.MediaDuplexState = _NET_IF_MEDIA_DUPLEX_STATE_MediaDuplexStateFull;
            state.XmitLinkSpeed = u64::from(megabits) * 1_000_000;
            state.RcvLinkSpeed = state.XmitLinkSpeed;
        } else {
            state.XmitLinkSpeed = THUFUR_LINK_SPEED_UNKNOWN;
            state.RcvLinkSpeed = THUFUR_LINK_SPEED_UNKNOWN;
        }
        let mut indication: NDIS_STATUS_INDICATION = zeroed();
        indication.Header = header(
            NDIS_OBJECT_TYPE_STATUS_INDICATION,
            THUFUR_STATUS_INDICATION_REVISION,
            THUFUR_STATUS_INDICATION_SIZE,
        );
        indication.SourceHandle = adapter.handle;
        indication.StatusCode = THUFUR_LINK_STATE;
        indication.StatusBuffer = (&raw mut state).cast();
        indication.StatusBufferSize = size_of_val(&state) as u32;
        NdisMIndicateStatusEx(adapter.handle, &mut indication);
    }
}

fn connect_state(up: bool) -> NET_IF_MEDIA_CONNECT_STATE {
    match up {
        true => _NET_IF_MEDIA_CONNECT_STATE_MediaConnectStateConnected,
        false => _NET_IF_MEDIA_CONNECT_STATE_MediaConnectStateDisconnected,
    }
}

/// # Safety
/// `adapter` is initializing, and NDIS reads the attributes during the call.
pub unsafe fn attributes(adapter: &mut Adapter) -> NDIS_STATUS {
    // SAFETY: Zeroed attribute unions are valid; their pointers outlive the
    // calls that read them.
    unsafe {
        let (up, megabits) = adapter.command(Device::link);
        let speed = u64::from(megabits) * 1_000_000;
        let mut attributes: NDIS_MINIPORT_ADAPTER_ATTRIBUTES = zeroed();
        let general = &mut attributes.GeneralAttributes;
        general.Header = header(
            NDIS_OBJECT_TYPE_MINIPORT_ADAPTER_GENERAL_ATTRIBUTES,
            THUFUR_GENERAL_REVISION,
            THUFUR_GENERAL_SIZE,
        );
        general.MediaType = _NDIS_MEDIUM_NdisMedium802_3;
        general.PhysicalMediumType = _NDIS_PHYSICAL_MEDIUM_NdisPhysicalMedium802_3;
        general.MtuSize = device::MTU;
        general.MaxXmitLinkSpeed = speed;
        general.XmitLinkSpeed = speed;
        general.MaxRcvLinkSpeed = speed;
        general.RcvLinkSpeed = speed;
        general.MediaConnectState = connect_state(up);
        general.MediaDuplexState = _NET_IF_MEDIA_DUPLEX_STATE_MediaDuplexStateFull;
        general.LookaheadSize = device::MTU + 14;
        general.MacOptions = NDIS_MAC_OPTION_COPY_LOOKAHEAD_DATA
            | NDIS_MAC_OPTION_TRANSFERS_NOT_PEND
            | NDIS_MAC_OPTION_NO_LOOPBACK;
        general.SupportedPacketFilters = PACKET_FILTERS;
        general.MaxMulticastListSize = MULTICAST;
        general.MacAddressLength = 6;
        general.PermanentMacAddress[..6].copy_from_slice(&adapter.mac);
        general.CurrentMacAddress[..6].copy_from_slice(&adapter.mac);
        general.AccessType = _NET_IF_ACCESS_TYPE_NET_IF_ACCESS_BROADCAST;
        general.DirectionType = _NET_IF_DIRECTION_TYPE_NET_IF_DIRECTION_SENDRECEIVE;
        general.ConnectionType = _NET_IF_CONNECTION_TYPE_NET_IF_CONNECTION_DEDICATED;
        general.IfType = IF_TYPE_ETHERNET_CSMACD as u16;
        general.IfConnectorPresent = 1;
        general.SupportedStatistics = NDIS_STATISTICS_FLAGS_VALID_DIRECTED_FRAMES_RCV
            | NDIS_STATISTICS_FLAGS_VALID_BYTES_RCV
            | NDIS_STATISTICS_FLAGS_VALID_DIRECTED_FRAMES_XMIT
            | NDIS_STATISTICS_FLAGS_VALID_BYTES_XMIT;
        general.SupportedOidList = SUPPORTED.as_ptr().cast_mut();
        general.SupportedOidListLength = size_of_val(&SUPPORTED) as u32;
        let status = NdisMSetMiniportAttributes(adapter.handle, &mut attributes);
        if !status_ok(status) {
            return status;
        }

        adapter.stage = 10;
        let (mut defaults, mut hardware) = (offload(), offload());
        let mut attributes: NDIS_MINIPORT_ADAPTER_ATTRIBUTES = zeroed();
        let offloads = &mut attributes.OffloadAttributes;
        offloads.Header = header(
            NDIS_OBJECT_TYPE_MINIPORT_ADAPTER_OFFLOAD_ATTRIBUTES,
            THUFUR_OFFLOAD_ATTRIBUTES_REVISION,
            THUFUR_OFFLOAD_ATTRIBUTES_SIZE,
        );
        offloads.DefaultOffloadConfiguration = &mut defaults;
        offloads.HardwareOffloadCapabilities = &mut hardware;
        NdisMSetMiniportAttributes(adapter.handle, &mut attributes)
    }
}

/// # Safety
/// `query` is the request's query data, with a buffer of its stated length.
unsafe fn answer(query: &mut _NDIS_OID_REQUEST__REQUEST_DATA__QUERY, value: &[u8]) -> NDIS_STATUS {
    // SAFETY: The copy stays within the length the request gives.
    unsafe {
        if (query.InformationBufferLength as usize) < value.len() {
            query.BytesNeeded = value.len() as u32;
            return THUFUR_BUFFER_TOO_SHORT;
        }
        ptr::copy_nonoverlapping(value.as_ptr(), query.InformationBuffer.cast(), value.len());
        query.BytesWritten = value.len() as u32;
        THUFUR_SUCCESS
    }
}

/// # Safety
/// As for [`answer`].
unsafe fn query(
    adapter: &Adapter,
    query: &mut _NDIS_OID_REQUEST__REQUEST_DATA__QUERY,
) -> NDIS_STATUS {
    // SAFETY: Each answer is plain data copied out by value.
    unsafe {
        let word = |value: u32| value.to_le_bytes();
        match query.Oid {
            OID_GEN_VENDOR_ID => answer(query, &word(0x0054_4846)),
            OID_GEN_VENDOR_DESCRIPTION => answer(query, b"Thufur Network Adapter\0"),
            OID_GEN_VENDOR_DRIVER_VERSION => answer(query, &word(0x0001)),
            OID_GEN_CURRENT_PACKET_FILTER => answer(query, &word(*adapter.filter.get())),
            OID_GEN_CURRENT_LOOKAHEAD => answer(query, &word(device::MTU + 14)),
            OID_802_3_PERMANENT_ADDRESS | OID_802_3_CURRENT_ADDRESS => answer(query, &adapter.mac),
            OID_802_3_MAXIMUM_LIST_SIZE => answer(query, &word(MULTICAST)),
            OID_GEN_INTERRUPT_MODERATION => {
                let mut moderation: NDIS_INTERRUPT_MODERATION_PARAMETERS = zeroed();
                moderation.Header = header(
                    NDIS_OBJECT_TYPE_DEFAULT,
                    THUFUR_MODERATION_REVISION,
                    THUFUR_MODERATION_SIZE,
                );
                moderation.InterruptModeration =
                    _NDIS_INTERRUPT_MODERATION_NdisInterruptModerationNotSupported;
                answer(query, bytes(&moderation))
            }
            OID_GEN_STATISTICS => {
                let counts = &adapter.statistics;
                let mut statistics: NDIS_STATISTICS_INFO = zeroed();
                statistics.Header = header(
                    NDIS_OBJECT_TYPE_DEFAULT,
                    THUFUR_STATISTICS_REVISION,
                    THUFUR_STATISTICS_SIZE,
                );
                statistics.SupportedStatistics = NDIS_STATISTICS_FLAGS_VALID_DIRECTED_FRAMES_RCV
                    | NDIS_STATISTICS_FLAGS_VALID_BYTES_RCV
                    | NDIS_STATISTICS_FLAGS_VALID_DIRECTED_FRAMES_XMIT
                    | NDIS_STATISTICS_FLAGS_VALID_BYTES_XMIT;
                statistics.ifHCInUcastPkts = counts.received.load(Ordering::Relaxed);
                statistics.ifHCInOctets = counts.received_bytes.load(Ordering::Relaxed);
                statistics.ifHCOutUcastPkts = counts.sent.load(Ordering::Relaxed);
                statistics.ifHCOutOctets = counts.sent_bytes.load(Ordering::Relaxed);
                statistics.ifOutDiscards = counts.dropped.load(Ordering::Relaxed);
                answer(query, bytes(&statistics))
            }
            _ => THUFUR_NOT_SUPPORTED,
        }
    }
}

fn bytes<T>(value: &T) -> &[u8] {
    // SAFETY: Callers pass zero-initialized C structures without padding
    // they did not zero.
    unsafe { core::slice::from_raw_parts(ptr::from_ref(value).cast(), size_of::<T>()) }
}

/// # Safety
/// `set` is the request's set data, with a buffer of its stated length.
unsafe fn set(adapter: &Adapter, set: &mut _NDIS_OID_REQUEST__REQUEST_DATA__SET) -> NDIS_STATUS {
    // SAFETY: Reads stay within the stated length; the filter is changed only
    // from OID requests, which NDIS serializes.
    unsafe {
        let length = set.InformationBufferLength;
        match set.Oid {
            OID_GEN_CURRENT_PACKET_FILTER => {
                if length < 4 {
                    set.BytesNeeded = 4;
                    return THUFUR_INVALID_LENGTH;
                }
                let packet_types = set.InformationBuffer.cast::<u32>().read_unaligned();
                if packet_types & !PACKET_FILTERS != 0 {
                    return THUFUR_NOT_SUPPORTED;
                }
                *adapter.filter.get() = packet_types;
                let mut control = adapter.control;
                adapter.command(|mmio| Device::filter(mmio, &mut control, filter(packet_types)));
                set.BytesRead = 4;
                THUFUR_SUCCESS
            }
            OID_GEN_CURRENT_LOOKAHEAD => {
                set.BytesRead = length;
                THUFUR_SUCCESS
            }
            // The device takes every multicast frame the filter's multicast
            // bits allow, so the list needs no programming.
            OID_802_3_MULTICAST_LIST => match length.is_multiple_of(6) && length / 6 <= MULTICAST {
                true => {
                    set.BytesRead = length;
                    THUFUR_SUCCESS
                }
                false => THUFUR_INVALID_LENGTH,
            },
            // The offloads stay as advertised; the stack asks for one per
            // packet only while it is enabled.
            OID_TCP_OFFLOAD_PARAMETERS | OID_OFFLOAD_ENCAPSULATION => {
                set.BytesRead = length;
                THUFUR_SUCCESS
            }
            _ => THUFUR_NOT_SUPPORTED,
        }
    }
}

pub unsafe extern "C" fn request(context: NDIS_HANDLE, request: PNDIS_OID_REQUEST) -> NDIS_STATUS {
    let adapter = adapter(context);
    // SAFETY: NDIS lends the request for the call, which completes it
    // synchronously.
    unsafe {
        let request = &mut *request;
        match request.RequestType {
            QUERY | STATISTICS => query(adapter, &mut request.DATA.QUERY_INFORMATION),
            SET => set(adapter, &mut request.DATA.SET_INFORMATION),
            _ => THUFUR_NOT_SUPPORTED,
        }
    }
}
