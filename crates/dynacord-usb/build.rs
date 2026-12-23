fn main() {
    println!("cargo:rerun-if-changed=src/pipewire_shim.c");
    println!("cargo:rerun-if-changed=src/pipewire_shim.h");

    #[cfg(feature = "pipewire")]
    {
        if std::path::Path::new("src/pipewire_shim.c").exists() {
            const PW_MISSING_MSG: &str = "libpipewire-0.3 development headers not found. Install libpipewire-0.3-dev (Debian/Ubuntu), pipewire-devel (Fedora/openSUSE), or pipewire (Arch), or build with --no-default-features.";

            // Probe without emitting cargo metadata first so we can compile
            // libdynacord_pw_shim before emitting -lpipewire-0.3. GNU ld with
            // --as-needed (notably on aarch64) requires dependent static libs
            // to precede the shared libraries whose symbols they reference.
            let lib = pkg_config::Config::new()
                .atleast_version("0.3.40")
                .cargo_metadata(false)
                .probe("libpipewire-0.3")
                .expect(PW_MISSING_MSG);

            let mut build = cc::Build::new();
            build.file("src/pipewire_shim.c");
            build.flag_if_supported("-Wall");
            build.flag_if_supported("-Wextra");
            build.flag_if_supported("-Wno-unused-parameter");
            for inc in &lib.include_paths {
                build.include(inc);
            }
            for (k, v) in &lib.defines {
                if let Some(val) = v {
                    build.define(k, val.as_str());
                } else {
                    build.define(k, None);
                }
            }
            build.compile("dynacord_pw_shim");

            // Now emit cargo:rustc-link-search / cargo:rustc-link-lib after
            // libdynacord_pw_shim so link order is always:
            //   ... -ldynacord_pw_shim ... -lpipewire-0.3
            pkg_config::Config::new()
                .atleast_version("0.3.40")
                .probe("libpipewire-0.3")
                .expect(PW_MISSING_MSG);
        }
    }
}
