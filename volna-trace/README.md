`volna-trace` loads immutable VTR and FST recordings from local files, in-memory images, or remote servers through a common API.
It offers hierarchy metadata, complete signal histories, transaction tracks, and activity indexes, with memory budgeting
and cooperative remote decoding. Hosts manage background execution, server connections, and packet transport.

FST sessions expose waveforms. Opening reads metadata and section boundaries. A batch of
selected handles shares one filtered decode and aliases share the resulting history.
Plain files stay seekable on disk. Wrapped and external gzip inputs expand into budgeted
memory. Use `OpenSpec::open_with` to supply a shared memory budget and cancel via the
progress callback. The default FST budget is 2 GiB. Decoder scratch is estimated from
section headers. FST time offsets and dump-off regions return errors.

Use trusted FST recordings. Section checks catch malformed framing before decoding,
but corrupt compressed streams can still trigger assertions inside `fst-reader`.
Native builds with panic unwinding report these as errors. The web build aborts
on panic and may require a reload.

Convert Kanata to VTR before loading. Initialize the VTR submodule, then run
`cargo test --locked -p volna-trace --all-targets` from the repository root with the pinned Rust toolchain.
