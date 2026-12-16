//! The exported C entry points. Every function contains panics, initializes
//! its outputs, and reports failure through `lcb_last_error_json`.

use crate::{
    buffer_slices, business, bytes_slice, document_mut, document_ref, into_bytes, json_value,
    plan_ref, require_out, write_json, LcbBytes, LcbDocument, LcbPlan, LcbStatus, LCB_ABI_VERSION,
};
use lcb_codecs::{Error, WriteResult};
use serde_json::json;

fn initialize_bytes(out: *mut LcbBytes) {
    if !out.is_null() {
        unsafe { out.write(LcbBytes::empty()) };
    }
}

fn initialize_handle<T>(out: *mut *mut T) {
    if !out.is_null() {
        unsafe { out.write(std::ptr::null_mut()) };
    }
}

fn publish(
    result: WriteResult,
    out_bytes: *mut LcbBytes,
    out_json: *mut LcbBytes,
) -> Result<(), Error> {
    let WriteResult { bytes, path, counts, diagnostics } = result;
    let report = json!({"path": path, "counts": counts, "diagnostics": diagnostics});
    write_json(out_json, &report)?;
    let bytes = bytes.map(into_bytes).unwrap_or_else(LcbBytes::empty);
    unsafe { out_bytes.write(bytes) };
    Ok(())
}

#[no_mangle]
pub extern "C" fn lcb_abi_version() -> u32 {
    LCB_ABI_VERSION
}

#[no_mangle]
pub extern "C" fn lcb_formats(out_json: *mut LcbBytes) -> LcbStatus {
    business(|| {
        initialize_bytes(out_json);
        require_out(out_json)?;
        write_json(out_json, &lcb_codecs::formats())
    })
}

#[no_mangle]
pub extern "C" fn lcb_detect(
    input_json: LcbBytes,
    buffers: *const LcbBytes,
    count: usize,
    out_json: *mut LcbBytes,
) -> LcbStatus {
    business(|| {
        initialize_bytes(out_json);
        require_out(out_json)?;
        unsafe {
            let raw = bytes_slice(input_json)?;
            let buffer_refs = buffer_slices(buffers, count)?;
            let value = json_value(raw, "The input JSON is required")?;
            let input = crate::wire::input_from_json(&value, &buffer_refs)?;
            write_json(out_json, &lcb_codecs::detect(&input)?)
        }
    })
}

#[no_mangle]
pub extern "C" fn lcb_parse(
    input_json: LcbBytes,
    buffers: *const LcbBytes,
    count: usize,
    options_json: LcbBytes,
    out_doc: *mut *mut LcbDocument,
    out_json: *mut LcbBytes,
) -> LcbStatus {
    business(|| {
        initialize_handle(out_doc);
        initialize_bytes(out_json);
        require_out(out_doc)?;
        require_out(out_json)?;
        unsafe {
            let raw = bytes_slice(input_json)?;
            let buffer_refs = buffer_slices(buffers, count)?;
            let value = json_value(raw, "The input JSON is required")?;
            let input = crate::wire::input_from_json(&value, &buffer_refs)?;
            let options = crate::wire::parse_options(bytes_slice(options_json)?)?;
            let document = lcb_codecs::parse(&input, &options)?;
            let report = json!({
                "format": &document.format,
                "diagnostics": &document.diagnostics,
            });
            write_json(out_json, &report)?;
            out_doc.write(Box::into_raw(Box::new(LcbDocument { inner: document })));
            Ok(())
        }
    })
}

#[no_mangle]
pub extern "C" fn lcb_prepare(
    doc: *const LcbDocument,
    base: *const LcbDocument,
    options_json: LcbBytes,
    out_plan: *mut *mut LcbPlan,
    out_json: *mut LcbBytes,
) -> LcbStatus {
    business(|| {
        initialize_handle(out_plan);
        initialize_bytes(out_json);
        require_out(out_plan)?;
        require_out(out_json)?;
        unsafe {
            let source = document_ref(doc)?;
            let base_doc = if base.is_null() { None } else { Some(document_ref(base)?) };
            let options = crate::wire::write_options(bytes_slice(options_json)?)?;
            let plan = lcb_codecs::prepare(source, base_doc, &options)?;
            let report = json!({
                "format": plan.format(),
                "counts": &plan.counts,
                "diagnostics": &plan.diagnostics,
            });
            write_json(out_json, &report)?;
            out_plan.write(Box::into_raw(Box::new(LcbPlan { inner: plan })));
            Ok(())
        }
    })
}

#[no_mangle]
pub extern "C" fn lcb_write(
    plan_handle: *const LcbPlan,
    output_json: LcbBytes,
    out_bytes: *mut LcbBytes,
    out_json: *mut LcbBytes,
) -> LcbStatus {
    business(|| {
        initialize_bytes(out_bytes);
        initialize_bytes(out_json);
        require_out(out_bytes)?;
        require_out(out_json)?;
        unsafe {
            let plan = plan_ref(plan_handle)?;
            let value = json_value(bytes_slice(output_json)?, "The output JSON is required")?;
            let output = crate::wire::output_from_json(&value)?;
            publish(lcb_codecs::write(plan, output)?, out_bytes, out_json)
        }
    })
}

#[no_mangle]
pub extern "C" fn lcb_convert(
    input_json: LcbBytes,
    buffers: *const LcbBytes,
    count: usize,
    parse_options_json: LcbBytes,
    base: *const LcbDocument,
    write_options_json: LcbBytes,
    output_json: LcbBytes,
    out_bytes: *mut LcbBytes,
    out_json: *mut LcbBytes,
) -> LcbStatus {
    business(|| {
        initialize_bytes(out_bytes);
        initialize_bytes(out_json);
        require_out(out_bytes)?;
        require_out(out_json)?;
        unsafe {
            let raw = bytes_slice(input_json)?;
            let buffer_refs = buffer_slices(buffers, count)?;
            let value = json_value(raw, "The input JSON is required")?;
            let input = crate::wire::input_from_json(&value, &buffer_refs)?;
            let parse_options = crate::wire::parse_options(bytes_slice(parse_options_json)?)?;
            let base_doc = if base.is_null() { None } else { Some(document_ref(base)?) };
            let write_options = crate::wire::write_options(bytes_slice(write_options_json)?)?;
            let output_value = json_value(bytes_slice(output_json)?, "The output JSON is required")?;
            let output = crate::wire::output_from_json(&output_value)?;
            let result = lcb_codecs::convert(
                &input,
                &parse_options,
                base_doc,
                &write_options,
                output,
            )?;
            publish(result, out_bytes, out_json)
        }
    })
}

#[no_mangle]
pub extern "C" fn lcb_list(
    doc: *const LcbDocument,
    kind_json: LcbBytes,
    offset: usize,
    limit: usize,
    out_json: *mut LcbBytes,
) -> LcbStatus {
    business(|| {
        initialize_bytes(out_json);
        require_out(out_json)?;
        unsafe {
            let document = document_ref(doc)?;
            let kind =
                crate::wire::json_string(bytes_slice(kind_json)?, "The kind JSON is required")?;
            write_json(out_json, &document.list(&kind, offset, limit)?)
        }
    })
}

#[no_mangle]
pub extern "C" fn lcb_get(
    doc: *const LcbDocument,
    kind_json: LcbBytes,
    id_json: LcbBytes,
    out_json: *mut LcbBytes,
) -> LcbStatus {
    business(|| {
        initialize_bytes(out_json);
        require_out(out_json)?;
        unsafe {
            let document = document_ref(doc)?;
            let kind =
                crate::wire::json_string(bytes_slice(kind_json)?, "The kind JSON is required")?;
            let id = crate::wire::json_string(bytes_slice(id_json)?, "The ID JSON is required")?;
            write_json(out_json, &document.get(&kind, &id)?)
        }
    })
}

#[no_mangle]
pub extern "C" fn lcb_read_asset(
    doc: *const LcbDocument,
    id_json: LcbBytes,
    offset: u64,
    length: usize,
    out_bytes: *mut LcbBytes,
) -> LcbStatus {
    business(|| {
        initialize_bytes(out_bytes);
        require_out(out_bytes)?;
        unsafe {
            let document = document_ref(doc)?;
            let id = crate::wire::json_string(bytes_slice(id_json)?, "The ID JSON is required")?;
            let bytes = document.read_asset(&id, offset, length)?;
            out_bytes.write(into_bytes(bytes));
            Ok(())
        }
    })
}

#[no_mangle]
pub extern "C" fn lcb_apply(
    doc: *mut LcbDocument,
    edits_json: LcbBytes,
    buffers: *const LcbBytes,
    count: usize,
) -> LcbStatus {
    business(|| unsafe {
        let document = document_mut(doc)?;
        let buffer_refs = buffer_slices(buffers, count)?;
        let edits = crate::wire::edits_from_json(bytes_slice(edits_json)?, &buffer_refs)?;
        document.apply(edits)
    })
}
