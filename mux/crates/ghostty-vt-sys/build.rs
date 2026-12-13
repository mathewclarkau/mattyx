//! Build script for `ghostty-vt-sys` (issues #239, #240).
//!
//! Resolves, downloads (or reads from `MTYX_VT_LIB_DIR`), SHA-256-verifies, and
//! links the prebuilt `libghostty-vt` static library published by
//! `.github/workflows/vt-libs.yml`. FFI bindings live committed in
//! `src/bindings.rs`, so neither Zig, `bindgen`, `clang`/`libclang`, nor the
//! `ghostty/` git submodule is invoked at build time.

use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

/// Release tag published by `.github/workflows/vt-libs.yml` (#238).
const VT_RELEASE_TAG: &str = "ghostty-vt-a78fe53ef-1";

const DEFAULT_URL_BASE: &str =
    "https://github.com/mathewclarkau/mattyx/releases/download/ghostty-vt-a78fe53ef-1";

struct TargetArtifact {
    rust_target: &'static str,
    asset_name: &'static str,
    native_lib_name: &'static str,
    rustc_link_name: &'static str,
    also_stage_mingw_a: bool,
    sha256: &'static str,
}

/// Target -> published release asset + pinned SHA-256 table (#238 / #239).
const ARTIFACTS: &[TargetArtifact] = &[
    TargetArtifact {
        rust_target: "x86_64-unknown-linux-gnu",
        asset_name: "libghostty-vt-x86_64-unknown-linux-gnu.a",
        native_lib_name: "libghostty-vt.a",
        rustc_link_name: "ghostty-vt",
        also_stage_mingw_a: false,
        sha256: "cb5fb7d2cce18fb036fbdee2846c5b7c362e5fa1565cef3e0a239c53c24ee05e",
    },
    TargetArtifact {
        rust_target: "aarch64-unknown-linux-gnu",
        asset_name: "libghostty-vt-aarch64-unknown-linux-gnu.a",
        native_lib_name: "libghostty-vt.a",
        rustc_link_name: "ghostty-vt",
        also_stage_mingw_a: false,
        sha256: "bcf57a216b4241e2dfeabc7278a148d1007a0a80bdc1ebc6395bfc9d1005a163",
    },
    TargetArtifact {
        rust_target: "x86_64-apple-darwin",
        asset_name: "libghostty-vt-x86_64-apple-darwin.a",
        native_lib_name: "libghostty-vt.a",
        rustc_link_name: "ghostty-vt",
        also_stage_mingw_a: false,
        sha256: "50bec957cecee7123db76062497c26fb38c251ddfdf55b79256eebd5e7f009e4",
    },
    TargetArtifact {
        rust_target: "aarch64-apple-darwin",
        asset_name: "libghostty-vt-aarch64-apple-darwin.a",
        native_lib_name: "libghostty-vt.a",
        rustc_link_name: "ghostty-vt",
        also_stage_mingw_a: false,
        sha256: "0b51e546c0e2d9a977ee035741d527369251d497933bdc019324a0d702b2b9d1",
    },
    TargetArtifact {
        rust_target: "x86_64-pc-windows-gnu",
        asset_name: "ghostty-vt-static-x86_64-pc-windows-gnu.lib",
        native_lib_name: "ghostty-vt-static.lib",
        rustc_link_name: "ghostty-vt-static",
        also_stage_mingw_a: true,
        sha256: "355ddc595d7b9b42c6b57aca59a37c7cc964d0e9519e807a133a94880598c78c",
    },
    TargetArtifact {
        rust_target: "x86_64-pc-windows-msvc",
        asset_name: "ghostty-vt-static-x86_64-pc-windows-msvc.lib",
        native_lib_name: "ghostty-vt-static.lib",
        rustc_link_name: "ghostty-vt-static",
        also_stage_mingw_a: false,
        sha256: "5acbd8739e56156a32c12b5f7d0dd9c47b25e459f210ec503a300bc06caf8b94",
    },
    TargetArtifact {
        rust_target: "aarch64-pc-windows-msvc",
        asset_name: "ghostty-vt-static-aarch64-pc-windows-msvc.lib",
        native_lib_name: "ghostty-vt-static.lib",
        rustc_link_name: "ghostty-vt-static",
        also_stage_mingw_a: false,
        sha256: "9da569d62e8c1b78ae426b2b046140463dd88ee09031ea18939a96aaff84bc13",
    },
];

fn main() {
    verify_sha256_self_test();

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=MTYX_VT_LIB_DIR");
    println!("cargo:rerun-if-env-changed=MTYX_VT_URL_BASE");
    println!("cargo:rerun-if-env-changed=MTYX_VT_SKIP_VERIFY");

    let target = env::var("TARGET").expect("CARGO must set TARGET");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("CARGO must set OUT_DIR"));

    let spec = ARTIFACTS.iter().find(|a| a.rust_target == target).unwrap_or_else(|| {
        let supported: Vec<&str> = ARTIFACTS.iter().map(|a| a.rust_target).collect();
        panic!(
            "ghostty-vt-sys: unsupported Rust target `{target}`.\n\
             Supported prebuilt targets: {}.\n\
             To link a custom local build, add the target entry or provide MTYX_VT_LIB_DIR.",
            supported.join(", ")
        );
    });

    let skip_verify = env::var("MTYX_VT_SKIP_VERIFY")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false);

    let verified_archive = if let Some(local_dir) = non_empty_env("MTYX_VT_LIB_DIR") {
        resolve_from_local_dir(Path::new(&local_dir), spec, skip_verify)
    } else {
        resolve_from_release(&out_dir, spec, skip_verify)
    };

    let stage_dir = out_dir.join("lib");
    fs::create_dir_all(&stage_dir).unwrap_or_else(|e| {
        panic!("ghostty-vt-sys: failed to create staging dir {}: {e}", stage_dir.display())
    });

    let staged_primary = stage_dir.join(spec.native_lib_name);
    copy_atomic(&verified_archive, &staged_primary);
    if spec.also_stage_mingw_a {
        let mingw_alias = stage_dir.join("libghostty-vt-static.a");
        copy_atomic(&verified_archive, &mingw_alias);
    }

    println!("cargo:rustc-link-search=native={}", stage_dir.display());
    println!("cargo:rustc-link-lib=static={}", spec.rustc_link_name);
}

fn non_empty_env(key: &str) -> Option<String> {
    match env::var(key) {
        Ok(val) if !val.trim().is_empty() => Some(val.trim().to_string()),
        _ => None,
    }
}

fn resolve_from_local_dir(dir: &Path, spec: &TargetArtifact, skip_verify: bool) -> PathBuf {
    println!("cargo:rerun-if-changed={}", dir.display());
    let by_asset = dir.join(spec.asset_name);
    let by_native = dir.join(spec.native_lib_name);
    let chosen = if by_asset.is_file() {
        by_asset
    } else if by_native.is_file() {
        by_native
    } else {
        panic!(
            "ghostty-vt-sys: MTYX_VT_LIB_DIR={} does not contain expected asset `{}` \
             (or `{}`) for target `{}` (expected sha256: {}).",
            dir.display(),
            spec.asset_name,
            spec.native_lib_name,
            spec.rust_target,
            spec.sha256
        );
    };
    println!("cargo:rerun-if-changed={}", chosen.display());

    if !skip_verify {
        let sidecar_path = PathBuf::from(format!("{}.sha256", chosen.display()));
        let expected_hash = if sidecar_path.is_file() {
            println!("cargo:rerun-if-changed={}", sidecar_path.display());
            let raw = fs::read_to_string(&sidecar_path).unwrap_or_else(|e| {
                panic!(
                    "ghostty-vt-sys: failed to read sidecar {} for asset `{}` \
                     (pinned sha256: {}): {e}",
                    sidecar_path.display(),
                    spec.asset_name,
                    spec.sha256
                )
            });
            let fname = chosen.file_name().and_then(|n| n.to_str()).unwrap_or(spec.asset_name);
            parse_sha256_sidecar(&raw, fname).unwrap_or_else(|err| {
                panic!(
                    "ghostty-vt-sys: malformed sidecar {} for asset `{}` \
                     (pinned sha256: {}): {err}",
                    sidecar_path.display(),
                    spec.asset_name,
                    spec.sha256
                )
            })
        } else {
            spec.sha256.to_ascii_lowercase()
        };

        let actual_hash = sha256_file(&chosen).unwrap_or_else(|e| {
            panic!(
                "ghostty-vt-sys: failed to hash {} (expected asset `{}`, expected sha256 `{}`): {e}",
                chosen.display(),
                spec.asset_name,
                expected_hash
            )
        });
        if actual_hash != expected_hash {
            panic!(
                "ghostty-vt-sys: SHA-256 mismatch for local archive {} (target `{}`).\n\
                 Expected asset:  {}\n\
                 Expected sha256: {}\n\
                 Actual sha256:   {}\n\
                 (If linking a custom local dev build intentionally, place a matching `.sha256` \
                 sidecar next to it via `scripts/sha256.sh gen` or set MTYX_VT_SKIP_VERIFY=1.)",
                chosen.display(),
                spec.rust_target,
                spec.asset_name,
                expected_hash,
                actual_hash
            );
        }
    }

    chosen
}

fn resolve_from_release(out_dir: &Path, spec: &TargetArtifact, skip_verify: bool) -> PathBuf {
    let custom_base = non_empty_env("MTYX_VT_URL_BASE");
    let url_base = custom_base
        .as_deref()
        .unwrap_or(DEFAULT_URL_BASE)
        .trim_end_matches('/');

    let cache_dir = shared_cache_dir(out_dir).join(VT_RELEASE_TAG);
    fs::create_dir_all(&cache_dir).unwrap_or_else(|e| {
        panic!("ghostty-vt-sys: failed to create cache dir {}: {e}", cache_dir.display())
    });

    let cached_archive = cache_dir.join(spec.asset_name);
    if cached_archive.is_file() && custom_base.is_none() {
        if let Ok(actual) = sha256_file(&cached_archive) {
            if actual.eq_ignore_ascii_case(spec.sha256) {
                return cached_archive;
            }
        }
        let _ = fs::remove_file(&cached_archive);
    }

    let asset_url = format!("{url_base}/{}", spec.asset_name);
    let sidecar_url = format!("{url_base}/{}.sha256", spec.asset_name);
    let pid = std::process::id();
    let tmp_sidecar = cache_dir.join(format!("{}.sha256.part-{pid}", spec.asset_name));
    let tmp_archive = cache_dir.join(format!("{}.part-{pid}", spec.asset_name));

    download_with_retries(&sidecar_url, &tmp_sidecar, spec);
    let sidecar_text = fs::read_to_string(&tmp_sidecar).unwrap_or_else(|e| {
        let _ = fs::remove_file(&tmp_sidecar);
        panic!(
            "ghostty-vt-sys: failed to read downloaded sidecar for `{}` (expected sha256 `{}`): {e}",
            spec.asset_name, spec.sha256
        )
    });
    let _ = fs::remove_file(&tmp_sidecar);

    let sidecar_hash = parse_sha256_sidecar(&sidecar_text, spec.asset_name).unwrap_or_else(|err| {
        panic!(
            "ghostty-vt-sys: invalid `.sha256` sidecar from {sidecar_url}.\n\
             Expected asset:  {}\n\
             Expected sha256: {}\n\
             Parse error:     {err}",
            spec.asset_name, spec.sha256
        )
    });

    if !skip_verify && custom_base.is_none() && !sidecar_hash.eq_ignore_ascii_case(spec.sha256) {
        panic!(
            "ghostty-vt-sys: remote `.sha256` sidecar from {sidecar_url} disagrees with pinned digest!\n\
             Expected asset:  {}\n\
             Pinned sha256:   {}\n\
             Sidecar sha256:  {}",
            spec.asset_name, spec.sha256, sidecar_hash
        );
    }

    download_with_retries(&asset_url, &tmp_archive, spec);

    let actual_hash = sha256_file(&tmp_archive).unwrap_or_else(|e| {
        let _ = fs::remove_file(&tmp_archive);
        panic!(
            "ghostty-vt-sys: failed to hash downloaded `{}` (expected sha256 `{}`): {e}",
            spec.asset_name, spec.sha256
        )
    });

    let expected_hash = if custom_base.is_some() {
        sidecar_hash
    } else {
        spec.sha256.to_ascii_lowercase()
    };

    if !skip_verify && actual_hash != expected_hash {
        let _ = fs::remove_file(&tmp_archive);
        panic!(
            "ghostty-vt-sys: SHA-256 verification FAILED for downloaded archive `{}` (target `{}`).\n\
             Download URL:    {asset_url}\n\
             Expected asset:  {}\n\
             Expected sha256: {expected_hash}\n\
             Actual sha256:   {actual_hash}",
            spec.asset_name, spec.rust_target, spec.asset_name
        );
    }

    if cached_archive.exists() {
        let _ = fs::remove_file(&cached_archive);
    }
    fs::rename(&tmp_archive, &cached_archive).unwrap_or_else(|_| {
        copy_atomic(&tmp_archive, &cached_archive);
        let _ = fs::remove_file(&tmp_archive);
    });

    cached_archive
}

fn shared_cache_dir(out_dir: &Path) -> PathBuf {
    for ancestor in out_dir.ancestors() {
        if ancestor.file_name().and_then(|n| n.to_str()) == Some("build") {
            if let Some(profile_dir) = ancestor.parent() {
                return profile_dir.join("mtyx-vt-cache");
            }
        }
    }
    out_dir.join("mtyx-vt-cache")
}

fn copy_atomic(src: &Path, dst: &Path) {
    let pid = std::process::id();
    let tmp = dst.with_extension(format!("part-{pid}"));
    fs::copy(src, &tmp).unwrap_or_else(|e| {
        panic!("ghostty-vt-sys: failed to copy {} -> {}: {e}", src.display(), tmp.display())
    });
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    fs::rename(&tmp, dst).unwrap_or_else(|e| {
        let _ = fs::remove_file(&tmp);
        panic!("ghostty-vt-sys: failed to stage {}: {e}", dst.display())
    });
}

fn download_with_retries(url: &str, dest: &Path, spec: &TargetArtifact) {
    const MAX_ATTEMPTS: u32 = 5;
    let mut last_err = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        let _ = fs::remove_file(dest);
        match try_download_once(url, dest) {
            Ok(()) if dest.is_file() => return,
            Ok(()) => {
                last_err = "downloader exited 0 but produced no output file".to_string();
            }
            Err(err) => {
                last_err = err;
            }
        }
        let _ = fs::remove_file(dest);
        if attempt < MAX_ATTEMPTS {
            let delay_secs = 2u64 << (attempt - 1);
            eprintln!(
                "ghostty-vt-sys: download attempt {attempt}/{MAX_ATTEMPTS} failed for {url} \
                 ({last_err}); retrying in {delay_secs}s..."
            );
            thread::sleep(Duration::from_secs(delay_secs));
        }
    }
    panic!(
        "ghostty-vt-sys: failed to download `{}` after {MAX_ATTEMPTS} attempts.\n\
         URL:             {url}\n\
         Target:          {}\n\
         Expected asset:  {}\n\
         Expected sha256: {}\n\
         Last error:      {last_err}\n\
         For offline / air-gapped builds, download the asset manually and set \
         MTYX_VT_LIB_DIR=/path/to/dir.",
        spec.asset_name, spec.rust_target, spec.asset_name, spec.sha256
    );
}

fn try_download_once(url: &str, dest: &Path) -> Result<(), String> {
    let dest_str = dest.to_str().ok_or_else(|| "non-UTF-8 destination path".to_string())?;

    // Primary: `curl` (present on Linux, macOS, and Windows 10+/Server 2019+).
    if let Ok(output) = Command::new("curl")
        .args(["-fsSL", "--connect-timeout", "20", "--max-time", "300", "-o", dest_str, url])
        .output()
    {
        if output.status.success() {
            return Ok(());
        }
        return Err(format!(
            "curl exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    // Fallback 1: `wget` on minimal Unix systems without curl.
    if !cfg!(windows) {
        if let Ok(output) =
            Command::new("wget").args(["-q", "-T", "60", "-O", dest_str, url]).output()
        {
            if output.status.success() {
                return Ok(());
            }
            return Err(format!(
                "wget exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }

    // Fallback 2: PowerShell on Windows if curl.exe is absent from PATH.
    if cfg!(windows) {
        let ps_cmd = format!(
            "$ProgressPreference = 'SilentlyContinue'; \
             Invoke-WebRequest -UseBasicParsing -Uri '{}' -OutFile '{}'",
            url.replace('\'', "''"),
            dest_str.replace('\'', "''")
        );
        if let Ok(output) =
            Command::new("powershell").args(["-NoProfile", "-Command", &ps_cmd]).output()
        {
            if output.status.success() {
                return Ok(());
            }
            return Err(format!(
                "powershell Invoke-WebRequest exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }

    Err("no HTTP downloader found on PATH (tried curl, wget, powershell)".to_string())
}

fn parse_sha256_sidecar(text: &str, expected_filename: &str) -> Result<String, String> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| "empty sidecar file".to_string())?;

    let mut parts = line.split_whitespace();
    let hex = parts.next().ok_or_else(|| "missing digest token".to_string())?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("expected 64-char hex digest, got `{hex}`"));
    }

    if let Some(raw_name) = parts.next() {
        let clean_name = raw_name.strip_prefix('*').unwrap_or(raw_name);
        let base = Path::new(clean_name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(clean_name);
        if base != expected_filename {
            return Err(format!(
                "sidecar names `{base}`, expected `{expected_filename}`"
            ));
        }
    }

    Ok(hex.to_ascii_lowercase())
}

// ---- Pure-Rust FIPS 180-4 SHA-256 (zero build-dependencies) ----

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(out, "{word:08x}");
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K256[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

fn verify_sha256_self_test() {
    assert_eq!(
        sha256_bytes(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_bytes(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}
