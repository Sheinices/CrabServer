use std::io;

use anyhow::{Result, ensure};

use crate::pipeline::Source;

pub fn write(source: &Source, index: usize, ass: bool, start_ns: u64, stop_ns: u64) -> Result<()> {
    ensure!(index < 128, "invalid subtitle index");
    let parser = if ass { "ssaparse !" } else { "" };
    // A subtitle may not have a cue near the start. Use the first video
    // packet to establish that seeking is available without waiting for it.
    let branches = format!(
        "d.video_0 ! queue ! identity name=clock ! fakesink sync=false async=false \
         d.subtitle_{index} ! queue name=cues ! identity name=captions ! {parser} \
         webvttenc ! appsink name=out async=false sync=false max-buffers=8"
    );
    let pipeline = source.pipeline(&branches)?;
    pipeline.end_at("clock", stop_ns, Some("cues"))?;
    pipeline.end_at("captions", stop_ns, None)?;
    pipeline.start_window(&["clock", "captions"], start_ns, stop_ns)?;
    let size = pipeline.copy_output(io::stdout().lock(), 1024 * 1024)?;
    if size == 0 {
        print!("WEBVTT\n\n");
    }
    Ok(())
}
