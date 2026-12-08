use std::fs;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read dir").flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

fn sources() -> Vec<(PathBuf, String)> {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(!files.is_empty());
    files
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).expect("read source");
            (path, text)
        })
        .collect()
}

#[test]
fn source_has_no_network_or_socket_code() {
    let forbidden = [
        "std::net",
        "TcpStream",
        "TcpListener",
        "UdpSocket",
        "UnixStream",
        "UnixListener",
        "UnixDatagram",
        "socket(",
        "socketpair",
    ];
    for (path, text) in sources() {
        for token in forbidden {
            assert!(
                !text.contains(token),
                "{} mentions `{token}`",
                path.display()
            );
        }
    }
}

// Split so this test file itself never contains the strings it forbids elsewhere.
#[test]
fn source_and_tests_name_no_vendor_host_and_no_credential_file() {
    let forbidden = [
        concat!("anthropic", ".com"),
        concat!("claude", ".ai"),
        concat!("openai", ".com"),
        concat!("chatgpt", ".com"),
        concat!("googleapis", ".com"),
        concat!(".credentials", ".json"),
        concat!("auth", ".json"),
        concat!("oauth", "_creds"),
    ];
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests"),
        &mut files,
    );
    for path in files {
        let text = fs::read_to_string(&path).expect("read file");
        for token in forbidden {
            assert!(
                !text.contains(token),
                "{} mentions `{token}`",
                path.display()
            );
        }
    }
}
