//! Module size: a generator (one function, `generate-part`) is held to
//! [`Limits::module_bytes`], a step plugin (a whole harness, `step`) to
//! [`Limits::step_module_bytes`], chosen by what the module declares. The
//! modules here are the committed chip generator and step fixture, padded
//! with a custom section, which changes nothing a module does.
#![cfg(feature = "step")]

use sparksmith_generator_abi::GeneratorRuntime;
use sparksmith_generators::{Limits, WasmiRuntime};
use std::path::Path;

fn repository() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

fn module(relative: &str) -> Result<Vec<u8>, String> {
    std::fs::read(repository().join(relative)).map_err(|e| format!("{relative}: {e}"))
}

/// `value` as unsigned LEB128.
fn leb(mut value: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

/// `module` with a custom section appended so it is `total` bytes long.
fn padded(mut module: Vec<u8>, total: usize) -> Vec<u8> {
    let name = b"padding";
    // Section id, size, name length, name, payload: solve for the payload.
    let mut payload = total.saturating_sub(module.len() + 1 + 5 + 1 + name.len());
    loop {
        let size = 1 + name.len() + payload;
        let section = 1 + leb(size).len() + size;
        let now = module.len() + section;
        if now == total || payload == 0 {
            break;
        }
        if now > total {
            payload -= now - total;
        } else {
            payload += total - now;
        }
    }
    let size = 1 + name.len() + payload;
    module.push(0);
    module.extend(leb(size));
    module.push(name.len() as u8);
    module.extend_from_slice(name);
    module.extend(std::iter::repeat_n(0u8, payload));
    module
}

const MIB: usize = 1024 * 1024;

#[test]
fn a_generator_over_its_bound_is_refused_naming_the_generator_bound() -> Result<(), String> {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let chip = module("library/generators/chip/chip.wasm")?;
    let large = padded(chip.clone(), MIB + 4096);
    assert_eq!(large.len(), MIB + 4096);
    // The generator entry refuses before parsing; a module loaded some
    // other way is held to the same bound when it describes itself as a
    // generator.
    for failure in [
        runtime.describe(&large).err(),
        runtime.load(&large).and_then(|l| l.describe()).err(),
    ] {
        let failure = failure.ok_or("the large generator was described")?;
        assert_eq!(
            failure.to_string(),
            format!(
                "The generator module is {} bytes, more than the {MIB} a generator may be. It was not run.",
                MIB + 4096
            )
        );
    }
    // Unpadded, and padded within the bound, it runs.
    assert!(runtime.describe(&chip).is_ok());
    assert!(runtime.describe(&padded(chip, MIB - 4096)).is_ok());
    Ok(())
}

#[test]
fn a_step_plugin_between_the_bounds_loads_and_over_its_own_is_refused() -> Result<(), String> {
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let fixture = module("crates/step-fixture/module/step-fixture.wasm")?;
    let between = padded(fixture.clone(), 2 * MIB);
    let loaded = runtime.load(&between).map_err(|f| f.to_string())?;
    let description = loaded.describe_harness().map_err(|f| f.to_string())?;
    assert_eq!(description.id, "step-fixture");
    // As a generator the same bytes are over the generator bound.
    assert!(
        loaded
            .describe()
            .is_err_and(|f| f.to_string().contains("a generator may be"))
    );
    let over = padded(fixture, 4 * MIB + 4096);
    let failure = match runtime.load(&over) {
        Ok(_) => return Err("a step plugin over 4 MiB loaded".into()),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.to_string(),
        format!(
            "The step plugin module is {} bytes, more than the {} a step plugin may be. It was not run.",
            4 * MIB + 4096,
            4 * MIB
        )
    );
    Ok(())
}
