// S2 firmware and desktop releases have separate lifecycles.
fn main() {
    println!("cargo:rerun-if-changed=S2-Mini-Bridge/CMakeLists.txt");
    let version = include_str!("S2-Mini-Bridge/CMakeLists.txt")
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("set(PROJECT_VER ")?
                .strip_suffix(')')
        })
        .expect("S2 firmware version");
    assert!(
        version.len() < 16
            && version.split('.').count() == 3
            && version.split('.').all(|x| x.parse::<u16>().is_ok())
    );
    println!("cargo:rustc-env=TAUTOG_FIRMWARE={version}");
}
