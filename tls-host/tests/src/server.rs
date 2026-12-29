//! The test server as a process: see `server/src/main.rs`.
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

pub struct Server {
    child: Child,
    dir: PathBuf,
    pub port: u16,
}

fn binary() -> PathBuf {
    if let Some(p) = std::env::var_os("NACRE_TLS_TEST_SERVER") {
        return p.into();
    }
    // The server is in target/debug. Where the test itself is depends on the cargo:
    // target/debug/deps/<test>, or a deeper folder below target/debug/build in newer ones.
    // A folder there can have the server's name too, so only a file counts.
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .skip(1)
        .map(|dir| dir.join("nacre-tls-test-server"))
        .find(|bin| bin.is_file())
        .unwrap_or_else(|| panic!("build the test server first: cargo build -p nacre-tls-test-server (looked above {})", exe.display()))
}

static N: AtomicU32 = AtomicU32::new(0);

/// The chain is DER, end certificate first.
pub struct Setup<'a> {
    pub chain: &'a [Vec<u8>],
    pub key_pkcs8: &'a [u8],
    pub mode: &'a str,
    pub body: usize,
    pub tls12: bool,
    pub flip_sig: bool,
    pub accept: usize,
    pub suite: Option<&'a str>,
    pub group: Option<&'a str>,
    pub unchecked: bool,
    pub report: bool,
    /// `--request-names`: how many names of how many bytes the server's `CertificateRequest` has.
    pub request: Option<(usize, usize)>,
}

impl<'a> Setup<'a> {
    pub fn new(chain: &'a [Vec<u8>], key_pkcs8: &'a [u8]) -> Setup<'a> {
        Setup { chain, key_pkcs8, mode: "normal", body: 1000, tls12: false, flip_sig: false, accept: 1, suite: None, group: None, unchecked: false, report: false, request: None }
    }
    pub fn mode(mut self, m: &'a str) -> Self {
        self.mode = m;
        self
    }
    pub fn body(mut self, n: usize) -> Self {
        self.body = n;
        self
    }
    /// The server offers only this suite (`TLS13_AES_256_GCM_SHA384`, ...).
    pub fn suite(mut self, s: &'a str) -> Self {
        self.suite = Some(s);
        self
    }
    /// The server offers only this group (`X25519`, `secp256r1`).
    pub fn group(mut self, g: &'a str) -> Self {
        self.group = Some(g);
        self
    }
    /// Serve the certificate with whatever key is given, even if it is not the certificate's.
    pub fn unchecked(mut self) -> Self {
        self.unchecked = true;
        self
    }
    /// Have the server write what it saw of the client's end of the connection (`Server::report`).
    pub fn report(mut self) -> Self {
        self.report = true;
        self
    }
    pub fn request_names(mut self, names: usize, len: usize) -> Self {
        self.request = Some((names, len));
        self
    }
    pub fn tls12(mut self) -> Self {
        self.tls12 = true;
        self
    }
    pub fn flip_sig(mut self) -> Self {
        self.flip_sig = true;
        self
    }

    pub fn start(self) -> Server {
        let dir = std::env::temp_dir().join(format!("nacre-tls-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let mut chain = Vec::new();
        for c in self.chain {
            chain.extend_from_slice(&(c.len() as u32).to_be_bytes());
            chain.extend_from_slice(c);
        }
        std::fs::write(dir.join("chain"), chain).unwrap();
        std::fs::write(dir.join("key"), self.key_pkcs8).unwrap();
        let mut cmd = Command::new(binary());
        cmd.arg("--chain").arg(dir.join("chain")).arg("--key").arg(dir.join("key"));
        cmd.args(["--mode", self.mode, "--body", &self.body.to_string(), "--accept", &self.accept.to_string()]);
        if let Some(s) = self.suite {
            cmd.args(["--suite", s]);
        }
        if let Some(g) = self.group {
            cmd.args(["--group", g]);
        }
        if self.tls12 {
            cmd.arg("--tls12");
        }
        if self.flip_sig {
            cmd.arg("--flip-sig");
        }
        if self.unchecked {
            cmd.arg("--unchecked");
        }
        if let Some((names, len)) = self.request {
            cmd.args(["--request-names", &names.to_string(), "--name-len", &len.to_string()]);
        }
        if self.report {
            cmd.arg("--report").arg(dir.join("report"));
        }
        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("the test server starts");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let port = line.trim().strip_prefix("port ").unwrap_or_else(|| panic!("the server said {line:?}")).parse().unwrap();
        Server { child, dir, port }
    }
}

impl Server {
    /// What the server wrote about the client's end (`--report`), waiting up to five seconds for it.
    pub fn report(&self) -> String {
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(self.dir.join("report")) {
                return s;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        "no report".into()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
