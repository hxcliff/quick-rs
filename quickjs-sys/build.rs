use std::{env, fs, path::PathBuf, process::Command};

const LIB_NAME: &str = "quickjs";

fn main() {
    let embed = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("embed");
    let quickjs = embed.join("quickjs");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    let target = env::var("TARGET").unwrap();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap();
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();

    let header = quickjs.join("quickjs.h");
    let mut binding = bindgen::builder()
        .header(header.to_str().unwrap())
        .clang_arg("-std=c11")
        .allowlist_item("(__)?(JS|js)_.*");

    match target_os.as_str() {
        "android" => {
            if let Ok(sysroot) = env::var("CARGO_NDK_SYSROOT_PATH") {
                binding = binding.clang_arg(format!("--sysroot={sysroot}"));
            }
            binding = binding.clang_arg(format!("--target={target}"));
        }
        "ios" => {
            if let Some(sdk) = apple_sdk_path("iphoneos") {
                binding = binding.clang_arg("-isysroot").clang_arg(sdk);
            }
            binding = binding.clang_arg(format!("--target={target}"));
        }
        "windows" if target_env == "msvc" => {
            binding = binding.clang_arg(format!("--target={target}"));
        }
        // ESP-IDF（xtensa / riscv32）：bindgen 必须按 32 位目标解析头文件，
        // 否则 JSValue（32 位下是 NaN boxing 的 u64）、size_t 等布局都会错。
        "espidf" => {
            let gcc = espidf_gcc(&target);
            let clang_target = if target_arch == "xtensa" { "xtensa" } else { "riscv32" };
            binding = binding.clang_arg("-target").clang_arg(clang_target);
            if let Some(sysroot) = gcc_output(&gcc, &["-print-sysroot"]) {
                binding = binding.clang_arg(format!("--sysroot={}", sysroot.trim()));
            }
            for dir in gcc_include_dirs(&gcc) {
                binding = binding.clang_arg(format!("-isystem{dir}"));
            }
        }
        _ => {}
    }

    binding
        .generate()
        .unwrap()
        .write_to_file(out_dir.join("bindings.rs"))
        .unwrap();

    let code_path = out_dir.join("quickjs");
    if code_path.exists() {
        fs::remove_dir_all(&code_path).unwrap();
    }
    copy_dir::copy_dir(&quickjs, &code_path).unwrap();
    fs::copy("static-functions.c", code_path.join("static-functions.c")).unwrap();

    let sources = [
        "dtoa.c",
        "libregexp.c",
        "libunicode.c",
        "quickjs.c",
        "static-functions.c",
    ];

    let mut cc = cc::Build::new();
    cc.files(sources.iter().map(|f| code_path.join(f)))
        .define("_GNU_SOURCE", None)
        .std("c11")
        .flag_if_supported("-Wno-implicit-fallthrough")
        .flag_if_supported("-Wno-sign-compare")
        .flag_if_supported("-Wno-missing-field-initializers")
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-unused-variable")
        .flag_if_supported("-Wno-unused-but-set-variable")
        .flag_if_supported("-Wno-unused-result")
        .flag_if_supported("-Wno-stringop-truncation")
        .flag_if_supported("-Wno-array-bounds")
        // quickjs.c 的 bigint 代码在 GCC 下有 maybe-uninitialized 误报（上游 issue #453）。
        .flag_if_supported("-Wno-maybe-uninitialized")
        .flag_if_supported("-Wno-format-truncation")
        .flag_if_supported("-Wno-format-zero-length")
        .flag_if_supported("-funsigned-char");

    if target_os == "espidf" {
        // 单片机上 Flash 比速度更紧：按体积优化。
        // xtensa 的 call 指令跳转范围有限，大代码必须用 -mlongcalls（ESP-IDF 默认也开）。
        // 不要 -fPIC：否则 QuickJS 里带指针的 const 表（各种 *_funcs）会进 .data.rel.ro，
        // 被 ESP-IDF 的链接脚本放到内部 RAM（约 12KB），而不是 Flash。
        cc.compiler(espidf_gcc(&target)).opt_level_str("s").pic(false);
        // newlib 只在 <alloca.h> 里声明 alloca，而 quickjs.c 只在 __sun 下才包含它
        cc.define("alloca", "__builtin_alloca");
        // xtensa newlib 的 int32_t/uint32_t 是 long，调试打印里的 %d/%x 会报一堆
        // -Wformat 警告（两者同为 32 位，无实际问题），和乐鑫官方 quickjs-ng 组件一样关掉。
        cc.flag("-Wno-format");
        if target_arch == "xtensa" {
            cc.flag("-mlongcalls");
        }
    } else {
        cc.opt_level(3);
    }

    if env::var("PROFILE").as_deref() == Ok("release") {
        cc.define("NDEBUG", None);
    }

    match target_os.as_str() {
        "windows" if target_env == "msvc" => {
            cc.define("WIN32_LEAN_AND_MEAN", None);
            cc.define("_WIN32_WINNT", "0x0601");

            cc.flag_if_supported("/experimental:c11atomics");
            if target_arch == "x86" {
                cc.flag_if_supported("/arch:SSE2");
            }
        }
        "android" => {
            println!("cargo:rustc-link-lib=dylib=m");
        }
        _ => {}
    }

    cc.compile(LIB_NAME);
}

/// ESP-IDF 的 GCC：优先用 `CC_<target>` 环境变量，否则按芯片推断（xtensa-esp32s3-elf-gcc 等）。
/// 注意 cc-rs 默认会选通用的 xtensa-esp-elf-gcc，它不带芯片配置，所以这里显式指定。
fn espidf_gcc(target: &str) -> String {
    let key = format!("CC_{}", target.replace('-', "_"));
    println!("cargo:rerun-if-env-changed={key}");
    if let Ok(cc) = env::var(&key) {
        return cc;
    }
    let chip = target.split('-').nth(1).unwrap_or("esp32");
    if target.starts_with("xtensa") {
        format!("xtensa-{chip}-elf-gcc")
    } else {
        "riscv32-esp-elf-gcc".to_string()
    }
}

fn gcc_output(gcc: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(gcc).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// GCC 的系统头文件搜索路径（newlib 等），交给 bindgen 用。
fn gcc_include_dirs(gcc: &str) -> Vec<String> {
    let Ok(output) = Command::new(gcc)
        .args(["-E", "-Wp,-v", "-xc", "/dev/null"])
        .output()
    else {
        return Vec::new();
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr
        .lines()
        .skip_while(|l| !l.starts_with("#include <...>"))
        .skip(1)
        .take_while(|l| !l.starts_with("End of search list"))
        .map(|l| l.trim().to_string())
        .collect()
}

fn apple_sdk_path(sdk: &str) -> Option<String> {
    let output = Command::new("xcrun")
        .args(["--sdk", sdk, "--show-sdk-path"])
        .output()
        .ok()?;

    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}
