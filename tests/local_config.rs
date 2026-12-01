/*
 * Eclipse Public License - v 2.0
 *
 *   THE ACCOMPANYING PROGRAM IS PROVIDED UNDER THE TERMS OF THIS ECLIPSE
 *   PUBLIC LICENSE ("AGREEMENT"). ANY USE, REPRODUCTION OR DISTRIBUTION
 *   OF THE PROGRAM CONSTITUTES RECIPIENT'S ACCEPTANCE OF THIS AGREEMENT.
 */

use std::fs;
use std::process::Command;

#[test]
fn test_config_set_rejects_invalid_config_file() {
    let home = tempfile::tempdir().expect("failed to create temp dir");
    let dir = home.path().join(".pgopr");
    fs::create_dir_all(&dir).expect("failed to create config dir");
    let file = dir.join("pgopr.toml");
    let original = "cluster_name = \"orders\"\nnamespace = \"prod\"\ndefault_storage = \"20\"\n";
    fs::write(&file, original).expect("failed to write config file");

    let pgopr = env!("CARGO_BIN_EXE_pgopr");
    let output = Command::new(pgopr)
        .args(["config", "set", "namespace", "staging"])
        .env("HOME", home.path())
        .output()
        .expect("failed to execute pgopr binary");

    assert!(
        !output.status.success(),
        "pgopr config set succeeded on an invalid config file, stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        fs::read_to_string(&file).expect("failed to read config file"),
        original
    );
}
