use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn run_command(cmd: &mut Command, what: &str) {
    let status = cmd.status().unwrap_or_else(|e| panic!("{what}: {e}"));
    assert!(status.success(), "{what} failed with {status}");
}

/// Copy a user-provided OSR checkout into OUT_DIR before removing backend-only
/// dependencies. Never edit the caller's checked-out source tree.
fn stage_external_source(source: &Path, target: &Path) {
    if target.exists() {
        fs::remove_dir_all(target).expect("remove previous staged OSR checkout");
    }
    fn copy_tree(source: &Path, target: &Path) {
        fs::create_dir_all(target).expect("create staged OSR directory");
        for entry in fs::read_dir(source).expect("read OSR source directory") {
            let entry = entry.expect("read OSR source entry");
            let name = entry.file_name();
            if matches!(name.to_str(), Some(".git" | "deps" | "build" | "target")) {
                continue;
            }
            let src = entry.path();
            let dst = target.join(name);
            if entry.file_type().expect("OSR source file type").is_dir() {
                copy_tree(&src, &dst);
            } else {
                fs::copy(&src, &dst).expect("copy staged OSR source file");
            }
        }
    }
    copy_tree(source, target);
}

/// OSR's CMakeLists unconditionally defines backend and test executables, but
/// Cargo only builds the routing library and its bridge. The [net] entry pulls
/// in LibreSSL (and a broken OpenBSD submodule), even though the router target
/// does not link to net or web-server.
fn exclude_backend_dependencies(source: &Path) {
    let pkg = source.join(".pkg");
    let input = fs::read_to_string(&pkg).expect("read pinned OSR .pkg manifest");
    let mut filtered = String::with_capacity(input.len());
    let mut skip = false;
    for line in input.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            skip = trimmed == "[net]";
        }
        if !skip {
            filtered.push_str(line);
        }
    }
    // The upstream OSR lockfile already pins this dependency, but its root
    // .pkg does not list it. Without the date-tz target, both date/tz.h
    // and date/iso_week.h are missing when OSR's library is compiled.
    const DATE_DEP: &str = "[date]\n  url=git@github.com:motis-project/date.git\n  branch=master\n  commit=ce88cc33b5551f66655614eeebb7c5b7189025fb\n";
    if !filtered.contains("[date]") {
        if !filtered.ends_with('\n') {
            filtered.push('\n');
        }
        filtered.push_str(DATE_DEP);
    }
    if filtered != input {
        fs::write(pkg, filtered).expect("write FFI-only OSR .pkg manifest");
        println!(
            "cargo:warning=Using routing-only OSR dependency manifest, with pinned date-tz and without net/LibreSSL"
        );
    }
}

fn replace_staged(root: &Path, path: &str, from: &str, to: &str) {
    let file = root.join(path);
    let old = fs::read_to_string(&file).expect("staged OSR source");
    if old.contains(to) {
        return;
    }
    assert_eq!(
        old.matches(from).count(),
        1,
        "OSR patch anchor not found: {}",
        path
    );
    fs::write(file, old.replacen(from, to, 1)).expect("write staged OSR patch");
}

fn patch_osr_loading(root: &Path) {
    replace_staged(
        root,
        "include/osr/ways.h",
        "ways(std::filesystem::path, cista::mmap::protection);",
        "ways(std::filesystem::path, cista::mmap::protection, bool = false);",
    );
    replace_staged(
        root,
        "include/osr/ways.h",
        "static cista::wrapped<routing> read(std::filesystem::path const&);",
        "static cista::wrapped<routing> read(std::filesystem::path const&, bool = false);",
    );
    replace_staged(
        root,
        "src/ways.cc",
        "#include \"osr/ways.h\"",
        "#include \"osr/ways.h\"\n#include \"osr/ffi_metadata_loading.h\"",
    );
    replace_staged(
        root,
        "src/ways.cc",
        "ways::ways(std::filesystem::path p, cista::mmap::protection const mode)",
        "ways::ways(std::filesystem::path p, cista::mmap::protection const mode, bool const mmap_meta)",
    );
    replace_staged(
        root,
        "src/ways.cc",
        "? routing::read(p_)",
        "? routing::read(p_, mmap_meta)",
    );
    replace_staged(
        root,
        "src/ways.cc",
        "std::filesystem::path const& p) {\n  return cista::read<ways::routing>(p / \"routing.bin\");",
        "std::filesystem::path const& p, bool const mmap_meta) {\n  return mmap_meta ? ffi_metadata_loading::read_private<ways::routing>(p / \"routing.bin\") : cista::read<ways::routing>(p / \"routing.bin\");",
    );
    replace_staged(
        root,
        "include/osr/lookup.h",
        "lookup(ways const&, std::filesystem::path, cista::mmap::protection);",
        "lookup(ways const&, std::filesystem::path, cista::mmap::protection, bool = false);",
    );
    replace_staged(
        root,
        "src/lookup.cc",
        "#include \"osr/lookup.h\"",
        "#include \"osr/lookup.h\"\n#include \"osr/ffi_metadata_loading.h\"",
    );
    replace_staged(
        root,
        "include/osr/lookup.h",
        "private:",
        "public:\n  cista::mmap const& ffi_rtree_mapping() const { return rtree_.nodes_.mmap_; }\n\nprivate:",
    );
    replace_staged(
        root,
        "src/lookup.cc",
        "cista::mmap::protection mode)\n    : p_{std::move(p)},",
        "cista::mmap::protection mode, bool const mmap_meta)\n    : p_{std::move(p)},",
    );
    replace_staged(
        root,
        "src/lookup.cc",
        "? *cista::read<cista::mm_rtree<way_idx_t>::meta>(\n                       p_ / \"rtree_meta.bin\")",
        "? (mmap_meta ? ffi_metadata_loading::read_value<cista::mm_rtree<way_idx_t>::meta>(p_ / \"rtree_meta.bin\") : *cista::read<cista::mm_rtree<way_idx_t>::meta>(p_ / \"rtree_meta.bin\"))",
    );
    fs::write(
        root.join("include/osr/ffi_metadata_loading.h"),
        include_str!("patches/ffi_metadata_loading.h"),
    )
    .expect("staged OSR mapper");
}

fn resolve_source(out: &Path) -> PathBuf {
    if let Some(dir) = env::var_os("OSR_SOURCE_DIR") {
        let path = fs::canonicalize(&dir).expect("canonicalize OSR_SOURCE_DIR");
        assert!(
            path.join("CMakeLists.txt").is_file()
                && path.join("include/osr/routing/route.h").is_file(),
            "OSR_SOURCE_DIR must point to the root of a MOTIS OSR checkout"
        );
        println!(
            "cargo:rerun-if-changed={}",
            path.join("CMakeLists.txt").display()
        );
        println!("cargo:rerun-if-changed={}", path.join(".pkg").display());
        let staged = out.join("osr-source");
        stage_external_source(&path, &staged);
        exclude_backend_dependencies(&staged);
        patch_osr_loading(&staged);
        return staged;
    }

    // Keep the import deterministic: never silently build the tip of master.
    const UPSTREAM: &str = "https://github.com/motis-project/osr.git";
    const PINNED: &str = "d53c174408a859f29be7bd5cfbf176cf9649cd06";
    let url = env::var("OSR_GIT_URL").unwrap_or_else(|_| UPSTREAM.into());
    let revision = env::var("OSR_REV").unwrap_or_else(|_| PINNED.into());
    let path = out.join("osr-source");

    if !path.join(".git").exists() {
        if path.exists() {
            fs::remove_dir_all(&path).expect("remove incomplete OSR checkout");
        }
        run_command(
            Command::new("git").arg("init").arg(&path),
            "initialize OSR source",
        );
        run_command(
            Command::new("git")
                .arg("-C")
                .arg(&path)
                .arg("remote")
                .arg("add")
                .arg("origin")
                .arg(&url),
            "set OSR origin",
        );
    }

    // This also repairs an interrupted clone or an OSR_REV change.
    run_command(
        Command::new("git")
            .arg("-C")
            .arg(&path)
            .arg("remote")
            .arg("set-url")
            .arg("origin")
            .arg(&url),
        "update OSR origin",
    );
    let actual = Command::new("git")
        .arg("-C")
        .arg(&path)
        .args(["rev-parse", "HEAD"])
        .output();
    let at_requested_revision = actual
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == revision);
    if !at_requested_revision {
        run_command(
            Command::new("git")
                .arg("-C")
                .arg(&path)
                .arg("fetch")
                .arg("--depth=1")
                .arg("origin")
                .arg(&revision),
            "fetch pinned OSR source",
        );
        run_command(
            Command::new("git")
                .arg("-C")
                .arg(&path)
                .arg("checkout")
                .arg("--force")
                .arg("--detach")
                .arg("FETCH_HEAD"),
            "checkout pinned OSR source",
        );
    }
    assert!(
        path.join("CMakeLists.txt").is_file(),
        "OSR checkout missing CMakeLists.txt"
    );
    exclude_backend_dependencies(&path);
    patch_osr_loading(&path);
    path
}

fn require_cxx23_library() {
    let compiler = env::var_os("CXX").unwrap_or_else(|| "c++".into());
    let mut child = Command::new(&compiler)
        .args(["-std=c++23", "-x", "c++", "-fsyntax-only", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("starting C++23 compiler");

    const PROBE: &str = r#"
#include <array>
#include <ranges>
#include <utility>
int main() {
    std::array<int, 2> a{1, 2}, b{3, 4};
    for (auto [x, y] : std::views::zip(a, b)) { (void)x; (void)y; }
    for (auto chunk : std::views::chunk(a, 1)) { (void)chunk; }
    if (a.empty()) std::unreachable();
}
"#;
    child
        .stdin
        .take()
        .expect("C++ compiler stdin")
        .write_all(PROBE.as_bytes())
        .expect("write C++23 feature test");
    let status = child.wait().expect("wait for C++23 feature test");
    assert!(
        status.success(),
        "MOTIS OSR requires C++23 library features (views::zip, views::chunk, std::unreachable). Use GCC 13+ (recommended GCC 14) and set CXX accordingly."
    );
}

/// CMake's build parallelism must be set on the Config itself: cmake-rs
/// supplies its own --parallel argument and can override environment values.
fn native_build_jobs() -> usize {
    if let Ok(value) = env::var("OSR_BUILD_JOBS") {
        let jobs = value.parse::<usize>().expect("OSR_BUILD_JOBS must be a positive integer");
        assert!((1..=64).contains(&jobs), "OSR_BUILD_JOBS must be between 1 and 64");
        return jobs;
    }
    // Large C++23 template translation units use significant memory. Use a
    // conservative memory budget, but no longer restrict large builders to 2.
    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
    #[cfg(target_os = "linux")]
    let memory_jobs = {
        // cgroup v2 limits take precedence over host RAM in CI/containers.
        let cgroup = fs::read_to_string("/sys/fs/cgroup/memory.max")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        let meminfo = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("MemAvailable:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
                .map(|kb| kb * 1024));
        let usable = match (cgroup, meminfo) {
            (Some(c), Some(m)) => Some(c.min(m)),
            (Some(c), None) => Some(c),
            (None, m) => m,
        };
        usable.map(|bytes| (bytes / (2 * 1024 * 1024 * 1024)).max(1) as usize)
    };
    #[cfg(not(target_os = "linux"))]
    let memory_jobs: Option<usize> = None;
    cpus.min(memory_jobs.unwrap_or(cpus)).clamp(1, 16)
}

fn main() {
    println!("cargo:rerun-if-env-changed=CXX");
    require_cxx23_library();
    println!("cargo:rerun-if-changed=src/lib.rs");
    println!("cargo:rerun-if-changed=include/router.h");
    println!("cargo:rerun-if-changed=cpp/router.cc");
    println!("cargo:rerun-if-changed=cpp/residency.h");
    println!("cargo:rerun-if-changed=patches/ffi_metadata_loading.h");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=OSR_SOURCE_DIR");
    println!("cargo:rerun-if-env-changed=OSR_GIT_URL");
    println!("cargo:rerun-if-env-changed=OSR_REV");
    println!("cargo:rerun-if-env-changed=OSR_BUILD_JOBS");
    println!("cargo:rerun-if-env-changed=CMAKE_GENERATOR");

    // Generate the header before CMake compiles router.cc.
    let mut bridge = cxx_build::bridge("src/lib.rs");
    bridge.include(".").std("c++23").compile("osr_ffi_cxx_glue");

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let root = fs::canonicalize(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"))
        .expect("canonicalize crate");
    let source = resolve_source(&out);
    let include_dir = out.join("cxxbridge").join("include");
    let lib_dir = out.join("native-lib");
    fs::create_dir_all(&lib_dir).expect("create native library output");
    let deferred = out.join("catenary-late.cmake");
    let project = out.join("catenary-project.cmake");

    // OSR must remain the top-level CMake project: it initializes its own
    // pinned pkg dependencies from cmake/pkg.cmake. Defer the extra target
    // until after OSR's CMakeLists.txt defines `osr`.
    // Raw string with REAL newlines. CMake cannot parse backslash-n text.
    // The guard prevents OSR's dependency projects from registering the hook.
    fs::write(
        &project,
        r#"
if(PROJECT_NAME STREQUAL "osr" AND CMAKE_CURRENT_SOURCE_DIR STREQUAL CMAKE_SOURCE_DIR)
  cmake_language(DEFER CALL include "${OSR_FFI_LATE_INCLUDE}")
endif()
"#,
    )
    .expect("write CMAKE_PROJECT_INCLUDE hook");
    fs::write(
        &deferred,
        r#"
# Pinned motis-project/osm 2311ac6 predates stricter GCC C++23 checks.
# These changes affect only Cargo's checked-out native dependency.
function(osr_ffi_fix_osm relative_path previous corrected)
  set(path "${CMAKE_SOURCE_DIR}/deps/osm/${relative_path}")
  if(NOT EXISTS "${path}")
    message(FATAL_ERROR "Pinned OSM dependency missing: ${path}")
  endif()
  file(READ "${path}" source)
  string(FIND "${source}" "${previous}" position)
  if(position EQUAL -1)
    string(FIND "${source}" "${corrected}" already_fixed)
    if(already_fixed EQUAL -1)
      message(FATAL_ERROR "Unexpected pinned OSM source in ${path}")
    endif()
    return()
  endif()
  string(REPLACE "${previous}" "${corrected}" updated "${source}")
  file(WRITE "${path}" "${updated}")
endfunction()

osr_ffi_fix_osm("include/osm/assembler/vec.h"
    "  constexpr explicit vec(const node_ref& nr) noexcept"
    "  explicit vec(const node_ref& nr) noexcept")
osr_ffi_fix_osm("include/osm/assembler/assembler_types.h"
    "      location location;"
    "      osm::location location;")
osr_ffi_fix_osm("include/osm/assembler/assembler_types.h"
    "  location location;"
    "  osm::location location;")
osr_ffi_fix_osm("include/osm/assembler/assembler_types.h"
    "  location_to_ring_map(location l,"
    "  location_to_ring_map(osm::location l,")
osr_ffi_fix_osm("include/osm/assembler/assembler_types.h"
    "  explicit location_to_ring_map(location l) noexcept"
    "  explicit location_to_ring_map(osm::location l) noexcept")
osr_ffi_fix_osm("include/osm/assembler/assembler_types.h"
    "  location location(const segment_list& segment_list) const noexcept"
    "  osm::location location(const segment_list& segment_list) const noexcept")
osr_ffi_fix_osm("include/osm/assembler/assembler_types.h"
    "  const node_ref& node_ref(const segment_list& segment_list) const noexcept"
    "  const osm::node_ref& node_ref(const segment_list& segment_list) const noexcept")
osr_ffi_fix_osm("include/osm/assembler/state.h"
    "  segment_list segment_list{};"
    "  osm::segment_list segment_list{};")
osr_ffi_fix_osm("include/osm/assembler/state.h"
    "  problem_reporter problem_reporter;"
    "  osm::problem_reporter problem_reporter;")

# Add private writable mapping to the pinned cista dependency.
function(osr_ffi_cista_replace old new)
  set(path "${CMAKE_SOURCE_DIR}/deps/cista/include/cista/mmap.h")
  if(NOT EXISTS "${path}")
    message(FATAL_ERROR "Pinned cista mmap.h unavailable: ${path}")
  endif()
  file(READ "${path}" contents)
  string(FIND "${contents}" "${old}" pos)
  if(pos EQUAL -1)
    string(FIND "${contents}" "${new}" already)
    if(already EQUAL -1)
      message(FATAL_ERROR "Unexpected cista source: ${old}")
    endif()
    return()
  endif()
  string(REPLACE "${old}" "${new}" updated "${contents}")
  file(WRITE "${path}" "${updated}")
endfunction()
osr_ffi_cista_replace(
  "    TMPFILE  // requires directory path"
  "    TMPFILE,  // requires directory path
    COPY_ON_WRITE")
osr_ffi_cista_replace(
  "      case protection::READ: return \"r\";"
  "      case protection::READ:
      case protection::COPY_ON_WRITE: return \"r\";")
osr_ffi_cista_replace(
  "prot_ == protection::READ ? PAGE_READONLY : PAGE_READWRITE"
  "prot_ == protection::READ ? PAGE_READONLY : prot_ == protection::COPY_ON_WRITE ? PAGE_WRITECOPY : PAGE_READWRITE")
osr_ffi_cista_replace(
  "prot_ == protection::READ ? FILE_MAP_READ : FILE_MAP_WRITE"
  "prot_ == protection::READ ? FILE_MAP_READ : prot_ == protection::COPY_ON_WRITE ? FILE_MAP_COPY : FILE_MAP_WRITE")
osr_ffi_cista_replace(
  "               MAP_SHARED, f_.fd(), OFFSET);"
  "               prot_ == protection::COPY_ON_WRITE ? MAP_PRIVATE : MAP_SHARED, f_.fd(), OFFSET);")
osr_ffi_cista_replace(
  "if (prot_ == protection::READ) {"
  "if (prot_ == protection::READ || prot_ == protection::COPY_ON_WRITE) {")

add_library(catenary_osr_bridge SHARED "${OSR_FFI_ROOT}/cpp/router.cc")
target_include_directories(catenary_osr_bridge PRIVATE
    "${OSR_FFI_ROOT}"
    "${OSR_FFI_CXX_INCLUDES}")
find_package(TBB CONFIG REQUIRED COMPONENTS tbb)
target_link_libraries(catenary_osr_bridge PRIVATE osr TBB::tbb)
# The OSR static library also instantiates parallel STL algorithms in
# elevation_storage.cc. Its extractor must link oneTBB explicitly; the
# bridge's private dependency does not propagate to another executable.
if(NOT TARGET osr-extract)
  message(FATAL_ERROR "Pinned OSR checkout has no osr-extract target")
endif()
# Upstream osr-extract uses the plain target_link_libraries signature.
# CMake rejects mixing plain and keyword signatures for one target.
target_link_libraries(osr-extract TBB::tbb)
target_compile_features(catenary_osr_bridge PRIVATE cxx_std_23)
# The generated CXX implementation is compiled by Cargo into the Rust
# executable. This shared library deliberately refers to its Str/Vec methods;
# requiring --no-undefined here incorrectly rejects that arrangement.
# The final Rust executable is checked with immediate dynamic binding in CI.
set_target_properties(catenary_osr_bridge PROPERTIES
    LIBRARY_OUTPUT_DIRECTORY "${OSR_FFI_LIB_DIR}"
    RUNTIME_OUTPUT_DIRECTORY "${OSR_FFI_LIB_DIR}")
"#,
    )
    .expect("late cmake include");

    let mut config = cmake::Config::new(&source);
    // Prefer Ninja for low-overhead parallel builds, while respecting explicit
    // CMAKE_GENERATOR and gracefully retaining Makefiles if Ninja is absent.
    if env::var_os("CMAKE_GENERATOR").is_none()
        && Command::new("ninja").arg("--version").output().is_ok_and(|o| o.status.success())
    {
        config.generator("Ninja");
    }
    let native_jobs = native_build_jobs();
    config.build_arg(format!("-j{native_jobs}"));
    config
        .build_target("catenary_osr_bridge")
        .define("CMAKE_PROJECT_INCLUDE", &project)
        .define("OSR_FFI_LATE_INCLUDE", &deferred)
        .define("OSR_FFI_ROOT", &root)
        .define("OSR_FFI_CXX_INCLUDES", &include_dir)
        .define("OSR_FFI_LIB_DIR", &lib_dir)
        .define("CMAKE_POSITION_INDEPENDENT_CODE", "ON")
        .define("BUILD_SHARED_LIBS", "OFF")
        .define("OSR_MIMALLOC", "OFF")
        // Upstream buildcache.cmake downloads a GitLab tarball without checking
        // the transfer or extraction result, then registers the binary as a
        // global compiler launcher. A partial download can therefore turn a
        // clean CI build into a native compiler crash. The optional compiler
        // cache is not needed by this FFI; disable it deterministically.
        .define("NO_BUILDCACHE", "ON")
        .define("CMAKE_EXPORT_COMPILE_COMMANDS", "ON")
        .define("CMAKE_CXX_FLAGS_DEBUG", "-O0 -g0")
        .define("CMAKE_C_FLAGS_DEBUG", "-O0 -g0");

    println!("cargo:warning=Building OSR with {native_jobs} native jobs (-O0 -g0 in Debug)");

    // OSR's .pkg pins git@github.com dependencies. CI must clone over HTTPS.
    // CMake's pkg download and source dependency fetch run as subprocesses.
    config
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "url.https://github.com/.insteadOf")
        .env("GIT_CONFIG_VALUE_0", "git@github.com:");
    let _ = config.build();

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=catenary_osr_bridge");

    // A dependency's rustc-link-arg does NOT propagate to its reverse dependencies.
    // Cargo makes this metadata available to a direct dependent's build.rs as
    // DEP_CATENARY_OSR_BRIDGE_LIB_DIR, letting the final binary emit its own RUNPATH.
    // This is deliberately the directory of the completed .so, not a CMake build dir.
    println!("cargo::metadata=lib_dir={}", lib_dir.display());

    if cfg!(target_os = "linux") {
        // Useful only for examples/tests/binaries built *in this package*.
        // Downstream binaries must set their own rpath using the metadata above.
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
    }
}
