# zenmp4

MP4 (ISO base media file format) for `zencodec-media`, sans-I/O: the
demuxer asks for byte ranges, and any `zencodec-io` driver (slice,
`ReadAt`, `Read`, async) answers them.

`Demuxer::step`, `Muxer::write_packet` and `Muxer::finish` accept an optional
borrowed Pulse. `None` adds no per-call control; parsing, limits and timing
validation still apply.

- Progressive files, `moov` before or after `mdat`.
- Fragmented files (`moov` with `mvex`, then `moof` + `mdat`).
- Packets in file order, with pts, dts, duration and random-access
  evidence.
- Seeking by time in both layouts. A fragmented file's first seek indexes
  every `moof` (range requests that skip each `mdat`), and later seeks
  reuse that index.
- Complete edit programs carried on `TrackTiming::edits` (empty gaps, media
  starts, finite durations and rational rates), with the legacy scalar edit
  delay retained only when it represents the whole program exactly. The
  ambiguous fragmented open-ended zero-duration media edit remains scalar
  compatibility evidence rather than a false zero-length trim.
- Configuration records as `codec_private`: `av1C`, `vpcC`, `avcC` and
  `hvcC` as they are; Opus `dOps` as an `OpusHead`; AAC `esds` as its
  AudioSpecificConfig; FLAC `dfLa` as `fLaC` plus its blocks.

`scripts/ffmpeg-oracle.sh` checks both directions (`just mp4-ffmpeg-oracle`
from the zenavif root). ffprobe must read FFmpeg-written files the same way
zenmp4 does. zenmp4's stream copies, in both layouts, must read the same in
ffprobe and decode to the original's frames in FFmpeg. Seeks into every
file must land where ffprobe's packet list says they should.

The muxer writes either layout:
- Progressive: `mdat` streamed, `moov` at the end, one patch for the
  `mdat` size.
- Fragmented: for destinations that cannot seek back, `moov` first and a
  fragment per video random-access point, with no patches.

Durations come from the next sample's decode time, so they are exact. An
AV1 track without an `av1C` gets one built from its first sequence header.

For exact supplied packet timing, use `Mp4Muxer::begin_exact_timing(tracks,
hint)`. It prepares the actual fragmented writer before exposing its header,
including for a seekable destination, so nonzero decode origins survive.
Every packet must supply an explicit duration; unrepresentable clocks, ranges,
decode gaps/overlaps and missing durations refuse before that packet changes
output. Missing DTS uses PTS as decode time. Preparation does not promise that
unknown future packets will fit; drivers retain and report prior publication
on failure. Metadata and workspace guarantees are separate.

The legacy `Muxer::begin` still allows inferred durations and progressive output.
`Muxer::begin_exact_timing` and `Muxer::begin_exact_presentation` use the same
native preparation through the standard zencodec-media trait hooks.

For explicit publication, call `Muxer::release_ready_fragment(pulse)` after
writing the packets for the desired boundary, then drain `take_output`. This
publishes queued samples with known durations without waiting for the next
video random-access packet. A trailing sample with an unknown duration stays
queued; empty releases add no fragment. The caller chooses which audio/video
packets belong in each boundary. The method requires begun fragmented output,
checks optional cancellation before mutation and does not bound pending
storage or network latency. The existing automatic fragment policy is unchanged.
`examples/mp4_remux.rs` accepts a `ready` mode; its optional positive packet
limit writes an unfinalized prefix for independent ffprobe/FFmpeg inspection.

Fragmented demuxing is forward-only for supported fragmentation layouts: after
sample data starts, the demuxer validates the run of sample extents inside the
current `mdat`, skips forward to its end, and never requires a rewind to the
`mdat` header before continuing with later fragments. Small overlaps are only
bytes already supplied in the caller's current input window.
