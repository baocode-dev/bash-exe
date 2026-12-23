//! Links the DLLs that few commands use so that Windows loads each on its
//! first call: loading them took a good part of the shell's start.

fn main() {
	println!("cargo:rerun-if-changed=build.rs");
	let target = |key: &str| std::env::var(key).unwrap_or_default();
	if target("CARGO_CFG_TARGET_OS") != "windows" || target("CARGO_CFG_TARGET_ENV") != "msvc" {
		return;
	}
	for dll in ["ws2_32", "advapi32", "iphlpapi", "userenv"] {
		println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}.dll");
	}
	println!("cargo:rustc-link-arg-bins=delayimp.lib");
}
