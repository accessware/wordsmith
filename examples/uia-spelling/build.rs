//! Asks for version 6 of the common controls, as real applications do, since its edit control is
//! a different one.
fn main() {
	println!("cargo:rerun-if-changed=build.rs");
	println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
	println!(
		"cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
	);
}
