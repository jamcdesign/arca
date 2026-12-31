fn main() {
    // Load WinFsp's DLL on first use, from wherever WinFsp is installed.
    winfsp::build::winfsp_link_delayload();
}
