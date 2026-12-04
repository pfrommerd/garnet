// Synchronous worker ABI. Rust owns all buffers; JS copies bytes during each callback.
#[link(wasm_import_module = "preview")]
unsafe extern "C" {
    fn read_draft(ptr: *mut u8, len: usize);
    fn emit_html(ptr: *const u8, len: usize);
    fn enqueue_fence(info: *const u8, ilen: usize, text: *const u8, tlen: usize) -> u32;
}

#[unsafe(no_mangle)]
pub extern "C" fn render_draft(len: usize) {
    let mut bytes = vec![0; len];
    // read_draft writes precisely len bytes; the JS host never retains pointers.
    unsafe { read_draft(bytes.as_mut_ptr(), len) };
    let html = crate::render(std::str::from_utf8(&bytes).unwrap(), |info, text| {
        let index = unsafe { enqueue_fence(info.as_ptr(), info.len(), text.as_ptr(), text.len()) };
        // Raw HTML in the source is escaped, so only this callback can emit these markers.
        format!("<!--garnet-fence:{index}-->\n")
    });
    unsafe { emit_html(html.as_ptr(), html.len()) };
}
