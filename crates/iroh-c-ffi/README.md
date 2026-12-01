# iroh `C` FFI

The C ABI over the idfon core that the Apple apps link
(`libiroh_c_ffi.dylib` / `.a`): daemon, IPC client, media and voice.

## Headers

There is no generated header. Each app declares the functions it calls in its
own C header, so a changed or removed export must change there too.
