fn main() {
    println!("cargo:rerun-if-changed=src/pipewire_shim.c");
    println!("cargo:rerun-if-changed=src/pipewire_shim.h");

    #[cfg(feature = "pipewire")]
    {
        if std::path::Path::new("src/pipewire_shim.c").exists() {
            let lib = pkg_config::Config::new()
                .atleast_version("0.3.40")
                .probe("libpipewire-0.3")
                .expect(
                    "libpipewire-0.3 development headers not found. Install libpipewire-0.3-dev (Debian/Ubuntu), pipewire-devel (Fedora/openSUSE), or pipewire (Arch), or build with --no-default-features.",
                );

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
        }
    }
}
