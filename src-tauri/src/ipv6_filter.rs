//! Read the live sing-tun strict-route policy from BFE. Its sublayer GUID is
//! generated per session. Identify it by its exact IPv6 permit for our core.
use std::{collections::HashMap, os::windows::ffi::OsStrExt, path::Path, ptr};
use windows_sys::{core::GUID, Win32::{Foundation::HANDLE, NetworkManagement::WindowsFilteringPlatform::*}};

fn key(g: GUID) -> (u32, u16, u16, [u8; 8]) { (g.data1, g.data2, g.data3, g.data4) }

#[derive(Default)]
struct Layer {
    core_permit: bool,
    block: Option<u64>,
    other_precedence: bool,
}

unsafe fn blob<'a>(value: *const FWP_BYTE_BLOB) -> Option<&'a [u8]> {
    let value = value.as_ref()?;
    if value.data.is_null() || !(1..=65536).contains(&value.size) { return None; }
    Some(std::slice::from_raw_parts(value.data, value.size as usize))
}

unsafe fn record(layer: &mut Layer, f: &FWPM_FILTER0, app: &[u8]) {
    if f.flags & FWPM_FILTER_FLAG_DISABLED != 0 { return; }
    // The core's filter forbids every connection except its own executable.
    // Unknown or higher priority exceptions in the same sublayer invalidate proof.
    if f.weight.r#type != FWP_UINT8 { layer.other_precedence = true; return; }
    let weight = f.weight.Anonymous.uint8;
    if weight == 12 && f.action.r#type == FWP_ACTION_BLOCK && f.numFilterConditions == 0 {
        layer.block = Some(f.filterId);
    } else if weight >= 12 {
        let own = weight == 13 && f.action.r#type == FWP_ACTION_PERMIT
            && f.numFilterConditions == 1 && f.filterCondition.as_ref().is_some_and(|c|
                key(c.fieldKey) == key(FWPM_CONDITION_ALE_APP_ID) && c.matchType == FWP_MATCH_EQUAL
                && c.conditionValue.r#type == FWP_BYTE_BLOB_TYPE
                && blob(c.conditionValue.Anonymous.byteBlob) == Some(app));
        layer.core_permit |= own;
        layer.other_precedence |= !own;
    }
}

pub(crate) fn active_block(core: &Path) -> Option<u64> {
    let path: Vec<u16> = core.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let mut app = ptr::null_mut();
        if FwpmGetAppIdFromFileName0(path.as_ptr(), &mut app) != 0 { return None; }
        let expected = blob(app).map(<[u8]>::to_vec);
        FwpmFreeMemory0((&mut app as *mut *mut FWP_BYTE_BLOB).cast());
        let expected = expected?;
        let mut engine: HANDLE = ptr::null_mut();
        if FwpmEngineOpen0(ptr::null(), 10, ptr::null(), ptr::null(), &mut engine) != 0 { return None; }
        let mut template: FWPM_FILTER_ENUM_TEMPLATE0 = std::mem::zeroed();
        template.layerKey = FWPM_LAYER_ALE_AUTH_CONNECT_V6;
        template.enumType = FWP_FILTER_ENUM_FULLY_CONTAINED;
        template.actionMask = u32::MAX;
        let mut enumeration = ptr::null_mut();
        let result = if FwpmFilterCreateEnumHandle0(engine, &template, &mut enumeration) == 0 {
            let result = scan(engine, enumeration, &expected);
            FwpmFilterDestroyEnumHandle0(engine, enumeration);
            result
        } else { None };
        FwpmEngineClose0(engine);
        result
    }
}

unsafe fn scan(engine: HANDLE, enumeration: HANDLE, app: &[u8]) -> Option<u64> {
    let mut layers = HashMap::<_, Layer>::new();
    for _ in 0..128 {
        let mut entries: *mut *mut FWPM_FILTER0 = ptr::null_mut();
        let mut count = 0;
        if FwpmFilterEnum0(engine, enumeration, 128, &mut entries, &mut count) != 0 { return None; }
        if !entries.is_null() {
            for &entry in std::slice::from_raw_parts(entries, count as usize) {
                if let Some(f) = entry.as_ref() {
                    record(layers.entry(key(f.subLayerKey)).or_default(), f, app);
                }
            }
            FwpmFreeMemory0((&mut entries as *mut *mut *mut FWPM_FILTER0).cast());
        }
        if count < 128 {
            return layers.values().filter(|l| l.core_permit && !l.other_precedence)
                .filter_map(|l| l.block).min();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_requires_matching_core_identity_and_no_other_high_priority_permit() {
        unsafe {
            let mut id = [1, 2, 3];
            let mut app = FWP_BYTE_BLOB { size: 3, data: id.as_mut_ptr() };
            let mut condition: FWPM_FILTER_CONDITION0 = std::mem::zeroed();
            condition.fieldKey = FWPM_CONDITION_ALE_APP_ID;
            condition.matchType = FWP_MATCH_EQUAL;
            condition.conditionValue.r#type = FWP_BYTE_BLOB_TYPE;
            condition.conditionValue.Anonymous.byteBlob = &mut app;
            let mut permit: FWPM_FILTER0 = std::mem::zeroed();
            permit.weight.r#type = FWP_UINT8;
            permit.weight.Anonymous.uint8 = 13;
            permit.action.r#type = FWP_ACTION_PERMIT;
            permit.numFilterConditions = 1;
            permit.filterCondition = &mut condition;
            let mut block: FWPM_FILTER0 = std::mem::zeroed();
            block.weight.r#type = FWP_UINT8;
            block.weight.Anonymous.uint8 = 12;
            block.action.r#type = FWP_ACTION_BLOCK;
            block.filterId = 72;
            let mut layer = Layer::default();
            block.flags = FWPM_FILTER_FLAG_DISABLED;
            record(&mut layer, &block, &id);
            assert_eq!(layer.block, None);
            block.flags = 0;
            record(&mut layer, &block, &id);
            record(&mut layer, &permit, &id);
            assert!(layer.core_permit && !layer.other_precedence && layer.block == Some(72));
            record(&mut layer, &permit, &[0, 1, 2]);
            assert!(layer.other_precedence);
        }
    }
}
