//! On-device text recognition for history images, so a screenshot can be found by the words in
//! it. macOS: Vision (VNRecognizeTextRequest, accurate, zh-Hans + en). Windows:
//! Windows.Media.Ocr with the user-profile languages (no Chinese language pack = Chinese text is
//! not recognised). Nothing leaves the machine. Other platforms: None.

/// Recognised text, lines joined by '\n'. None = nothing recognised or OCR unavailable.
pub fn recognize(png: &[u8]) -> Option<String> {
    imp::recognize(png).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(target_os = "macos")]
mod imp {
    use objc::runtime::Object;
    use objc::{class, msg_send, sel, sel_impl};
    type Id = *mut Object;

    #[link(name = "Vision", kind = "framework")]
    extern "C" {}

    unsafe fn nsstring(s: &str) -> Id {
        let c = std::ffi::CString::new(s).unwrap_or_default();
        msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()] // autoreleased
    }

    unsafe fn to_string(ns: Id) -> Option<String> {
        if ns.is_null() {
            return None;
        }
        let p: *const std::os::raw::c_char = msg_send![ns, UTF8String];
        if p.is_null() {
            return None;
        }
        Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
    }

    pub fn recognize(png: &[u8]) -> Option<String> {
        unsafe {
            let pool: Id = msg_send![class!(NSAutoreleasePool), new];
            let out = (|| {
                let data: Id = msg_send![class!(NSData), dataWithBytes: png.as_ptr() length: png.len()];
                let req: Id = msg_send![class!(VNRecognizeTextRequest), alloc];
                let req: Id = msg_send![req, init];
                if req.is_null() {
                    return None;
                }
                let _: () = msg_send![req, setRecognitionLevel: 0isize]; // accurate
                let _: () = msg_send![req, setUsesLanguageCorrection: true];
                let langs = [nsstring("zh-Hans"), nsstring("en-US")];
                let arr: Id = msg_send![class!(NSArray), arrayWithObjects: langs.as_ptr() count: langs.len()];
                let _: () = msg_send![req, setRecognitionLanguages: arr];
                let opts: Id = msg_send![class!(NSDictionary), dictionary];
                let handler: Id = msg_send![class!(VNImageRequestHandler), alloc];
                let handler: Id = msg_send![handler, initWithData: data options: opts];
                let reqs: Id = msg_send![class!(NSArray), arrayWithObject: req];
                let mut err: Id = std::ptr::null_mut();
                let ok: bool = msg_send![handler, performRequests: reqs error: &mut err];
                let mut lines = Vec::new();
                if ok {
                    let results: Id = msg_send![req, results];
                    let n: usize = if results.is_null() { 0 } else { msg_send![results, count] };
                    for i in 0..n {
                        let obs: Id = msg_send![results, objectAtIndex: i];
                        let cands: Id = msg_send![obs, topCandidates: 1usize];
                        let c: usize = if cands.is_null() { 0 } else { msg_send![cands, count] };
                        if c > 0 {
                            let top: Id = msg_send![cands, objectAtIndex: 0usize];
                            let s: Id = msg_send![top, string];
                            if let Some(t) = to_string(s) {
                                lines.push(t);
                            }
                        }
                    }
                }
                let _: () = msg_send![handler, release];
                let _: () = msg_send![req, release];
                Some(lines.join("\n"))
            })();
            let _: () = msg_send![pool, drain];
            out
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use ::windows::Graphics::Imaging::BitmapDecoder;
    use ::windows::Media::Ocr::OcrEngine;
    use ::windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

    pub fn recognize(png: &[u8]) -> Option<String> {
        let stream = InMemoryRandomAccessStream::new().ok()?;
        let writer = DataWriter::CreateDataWriter(&stream).ok()?;
        writer.WriteBytes(png).ok()?;
        writer.StoreAsync().ok()?.get().ok()?;
        writer.FlushAsync().ok()?.get().ok()?;
        writer.DetachStream().ok()?;
        stream.Seek(0).ok()?;
        let decoder = BitmapDecoder::CreateAsync(&stream).ok()?.get().ok()?;
        let bitmap = decoder.GetSoftwareBitmapAsync().ok()?.get().ok()?;
        let engine = OcrEngine::TryCreateFromUserProfileLanguages().ok()?;
        let result = engine.RecognizeAsync(&bitmap).ok()?.get().ok()?;
        let lines = result.Lines().ok()?;
        let mut out = Vec::new();
        for line in lines {
            if let Ok(t) = line.Text() {
                out.push(t.to_string_lossy());
            }
        }
        Some(out.join("\n"))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod imp {
    pub fn recognize(_png: &[u8]) -> Option<String> {
        None
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    /// Real Vision run on a rendered PNG. Ignored by default (slow, needs the OS framework);
    /// run with --ignored to check OCR end to end.
    #[test]
    #[ignore]
    fn vision_reads_rendered_text() {
        let png = std::fs::read(std::env::var("OCR_FIXTURE").unwrap_or("/tmp/clipsync_ocr_fixture.png".into())).unwrap();
        let text = super::recognize(&png).unwrap_or_default();
        println!("OCR: {text:?}");
        assert!(text.contains("Clipsync"), "got {text:?}");
    }
}
