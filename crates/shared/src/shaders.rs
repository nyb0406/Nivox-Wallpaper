use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};

use crate::Scaling;

pub const MAX_SHADER_BYTES: u64 = 512 * 1024;
const SPIRV_MAGIC: u32 = 0x0723_0203;

pub const VERTEX: &str = r"
struct Varyings {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}
@vertex fn vs_main(@builtin(vertex_index) index: u32) -> Varyings {
    let uv = vec2f(f32((index << 1u) & 2u), f32(index & 2u));
    return Varyings(vec4f(uv * vec2f(2, -2) + vec2f(-1, 1), 0, 1), uv);
}";

/// Matching HLSL vertex shader for D3D12 FXC / `HlslPassthrough` fallback when
/// no SPIR-V-capable `dxc.exe` is available.
pub const VERTEX_HLSL: &str = r"
struct Varyings {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};
Varyings vs_main(uint index : SV_VertexID) {
    Varyings o;
    float2 uv = float2(float((index << 1u) & 2u), float(index & 2u));
    o.position = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}";

pub fn uniforms(
    dimensions: [u32; 2],
    seconds: f32,
    tint: [u8; 3],
    audio: [f32; 4],
    mouse: [f32; 4],
    scaling: Scaling,
    source_aspect: f32,
) -> [f32; 20] {
    let [w, h] = dimensions;
    let aspect = w as f32 / h.max(1) as f32;
    let ratio = aspect / source_aspect;
    let (sx, sy) = match scaling {
        Scaling::Fill | Scaling::Span => (ratio.min(1.0), ratio.recip().min(1.0)),
        Scaling::Fit => (ratio.max(1.0), ratio.recip().max(1.0)),
        Scaling::Stretch => (1.0, 1.0),
    };
    [
        w as f32,
        h as f32,
        seconds,
        aspect,
        tint[0] as f32 / 255.0,
        tint[1] as f32 / 255.0,
        tint[2] as f32 / 255.0,
        1.0,
        audio[0],
        audio[1],
        audio[2],
        audio[3],
        sx,
        sy,
        0.0,
        0.0,
        mouse[0],
        mouse[1],
        mouse[2],
        mouse[3],
    ]
}

/// Validate WGSL source before passing it to naga/wgpu.
pub fn validate_wgsl_source(source: &str) -> Result<()> {
    if source.trim().is_empty() {
        bail!("Shader file is empty.");
    }
    if source.contains('\0') {
        bail!("Shader file contains null bytes.");
    }
    Ok(())
}

/// Validate HLSL source before passing it to DXC (blocks `#include` file reads
/// and null bytes).
pub fn validate_hlsl_source(source: &str) -> Result<()> {
    if source.trim().is_empty() {
        bail!("Shader file is empty.");
    }
    if source.contains('\0') {
        bail!("Shader file contains null bytes.");
    }
    for line in source.lines() {
        let trimmed = line.trim_start();
        if let Some(after_hash) = trimmed.strip_prefix('#') {
            let directive = after_hash.trim_start();
            if directive.strip_prefix("include").is_some_and(|rest| {
                rest.is_empty()
                    || rest.starts_with(char::is_whitespace)
                    || rest.starts_with(['"', '<'])
            }) {
                bail!("HLSL #include directives are not permitted for security reasons.");
            }
        }
    }
    Ok(())
}

fn valid_dxc_candidate(candidate: PathBuf) -> Option<PathBuf> {
    let validated = crate::validate_local_file(&candidate, None).ok()?;
    let name = validated.file_name()?.to_str()?;
    name.eq_ignore_ascii_case("dxc.exe").then_some(validated)
}

/// Validate and read a local `.hlsl` shader file (`<= MAX_SHADER_BYTES`).
pub fn read_hlsl(path: &Path) -> Result<String> {
    let validated = crate::validate_local_file(path, Some(MAX_SHADER_BYTES))?;
    if !validated
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("hlsl"))
    {
        bail!("Expected an .hlsl shader file.");
    }
    let source = fs::read_to_string(&validated).context("Shader file must be valid UTF-8")?;
    validate_hlsl_source(&source)?;
    Ok(source)
}

/// Parse and validate a raw little-endian SPIR-V byte slice.
fn parse_spirv_bytes(bytes: &[u8]) -> Option<Vec<u32>> {
    if bytes.len() < 20 || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let words: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_le_bytes(*chunk))
        .collect();
    (words.first().copied() == Some(SPIRV_MAGIC)).then_some(words)
}

/// Load a precompiled sibling `<stem>.spv` file next to an `.hlsl` shader,
/// returning `None` if absent or invalid SPIR-V.
pub fn find_precompiled_spirv(hlsl_path: &Path) -> Option<Vec<u32>> {
    hlsl_path.file_stem()?;
    let spv_path = hlsl_path.with_extension("spv");
    let validated = crate::validate_local_file(&spv_path, Some(4 * 1024 * 1024)).ok()?;
    let bytes = fs::read(&validated).ok()?;
    parse_spirv_bytes(&bytes)
}

/// Return all local `dxc.exe` candidates in priority order (bundled first).
pub fn find_dxc_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut push = |candidate: PathBuf| {
        if let Some(valid) = valid_dxc_candidate(candidate)
            && !candidates.contains(&valid)
        {
            candidates.push(valid);
        }
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        push(dir.join("tools/dxc/dxc.exe"));
    }
    if let Some(custom) = std::env::var_os("NIVOX_DXC") {
        push(PathBuf::from(custom));
    }
    if let Some(sdk) = std::env::var_os("VULKAN_SDK") {
        push(PathBuf::from(sdk).join("Bin/dxc.exe"));
    }
    if let Some(pf86) = std::env::var_os("ProgramFiles(x86)") {
        let root = PathBuf::from(pf86).join("Windows Kits/10/bin");
        if let Ok(entries) = fs::read_dir(root) {
            let mut versions: Vec<_> = entries
                .filter_map(|entry| entry.ok().map(|e| e.path().join("x64/dxc.exe")))
                .collect();
            versions.sort();
            for candidate in versions.into_iter().rev() {
                push(candidate);
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            push(dir.join("dxc.exe"));
        }
    }
    candidates
}

/// Locate the highest-priority local `dxc.exe`.
pub fn find_dxc() -> Option<PathBuf> {
    find_dxc_candidates().into_iter().next()
}

/// Safely compile a validated local `.hlsl` file to SPIR-V words using DXC
/// inside an isolated temporary directory (preventing CLI flag/`@`-response
/// injection and `#include` file disclosure).
pub fn compile_hlsl(path: &Path) -> Result<Vec<u32>> {
    let source = read_hlsl(path)?;
    let compilers = find_dxc_candidates();
    if compilers.is_empty() {
        bail!("HLSL shaders require DXC (tools\\dxc\\dxc.exe), which was not found.");
    }
    let temp = tempfile::tempdir()?;
    let input = temp.path().join("shader.hlsl");
    let output = temp.path().join("fragment.spv");
    fs::write(&input, source.as_bytes())?;
    let mut last_error = None;
    for compiler in compilers {
        let _ = fs::remove_file(&output);
        let result = match Command::new(&compiler)
            .args([
                "-spirv",
                "-fvk-use-dx-layout",
                "-T",
                "ps_6_0",
                "-E",
                "fs_main",
                "-Fo",
            ])
            .arg(&output)
            .arg(&input)
            .current_dir(temp.path())
            .creation_flags(0x08000000)
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) => output,
            Err(error) => {
                last_error = Some(format!("{}: {error}", compiler.display()));
                continue;
            }
        };
        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            let msg = stderr.trim();
            let lower = msg.to_ascii_lowercase();
            // Skip broken/non-SPIR-V DXC binaries (e.g., Windows SDK without SPIR-V CodeGen)
            // and try the next candidate; fail fast on genuine HLSL syntax errors.
            if (msg.contains("-spirv") && lower.contains("unknown"))
                || lower.contains("spir-v codegen not available")
                || msg.is_empty()
            {
                last_error = Some(if msg.is_empty() {
                    format!("{} exited with {}", compiler.display(), result.status)
                } else {
                    msg.to_owned()
                });
                continue;
            }
            bail!("{msg}");
        }
        let bytes = fs::read(&output).context("DXC did not produce a SPIR-V output")?;
        let Some(words) = parse_spirv_bytes(&bytes) else {
            last_error = Some("DXC produced an invalid SPIR-V module.".into());
            continue;
        };
        return Ok(words);
    }
    bail!(
        "{}",
        last_error.unwrap_or_else(|| "No working SPIR-V DXC compiler was found.".into())
    )
}
