// Prints the Info.plist for the jamjar Audio Unit component bundle. Runs on
// any OS (the plist is pure formatting), so CI can generate it in the build
// job and `build-au.sh` drops it into the .component without a Mac round-trip.

fn main() {
    let plist = manguebyte_au::__private::info_plist::<jamjar_au::JamJarAu>(
        "jamjar-au",
        "com.jamjar.au",
        env!("CARGO_PKG_VERSION"),
    );
    print!("{plist}");
}
