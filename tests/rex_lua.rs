use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const REX_INSTALLS: [&str; 2] = [
    "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex",
    "Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex",
];
const SERVER_READY_WITHIN: Duration = Duration::from_secs(10);
const LUA_SUITES: [&str; 1] = ["tests/lua/wingmen_test.lua"];

fn rex_binary() -> PathBuf {
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|dir| dir.join("rex"));
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let installed = REX_INSTALLS.iter().map(|path| home.join(path));
    on_path.chain(installed).find(|path| path.is_file()).unwrap_or_else(|| {
        panic!("the Lua tests run under Rex, and no rex binary was found on PATH or in the app")
    })
}

fn rex_command(rex: &Path) -> Command {
    let mut command = Command::new(rex);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("REX_") {
            command.env_remove(name);
        }
    }
    command
}

struct Server {
    child: Child,
    endpoint: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_server(rex: &Path, dir: &Path) -> Server {
    let socket = dir.join("s.sock");
    let endpoint = format!("unix://{}", socket.display());
    let config = dir.join("init.lua");
    std::fs::write(&config, "").unwrap();
    let child = rex_command(rex)
        .args(["server", "run", "--restore=false", "--listen", &endpoint])
        .arg("--state-dir")
        .arg(dir.join("state"))
        .arg("--config")
        .arg(&config)
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(dir.join("server.log")).unwrap())
        .spawn()
        .expect("rex server runs");
    let mut server = Server { child, endpoint };
    let deadline = Instant::now() + SERVER_READY_WITHIN;
    while !socket.exists() {
        let exited = server.child.try_wait().unwrap().is_some();
        if exited || Instant::now() > deadline {
            let log = std::fs::read_to_string(dir.join("server.log")).unwrap_or_default();
            panic!("the throwaway Rex server never listened:\n{log}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    server
}

#[test]
fn the_rex_lua_modules_pass_their_suites_under_rex_own_lua() {
    let rex = rex_binary();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let modules = root.join("skills/remex/rex");
    let dir = tempfile::tempdir().unwrap();
    let server = start_server(&rex, dir.path());
    for suite in LUA_SUITES {
        let out = rex_command(&rex)
            .args(["--autostart=false", "-S", &server.endpoint, "do"])
            .arg(root.join(suite))
            .arg(format!("dir={}", modules.display()))
            .output()
            .expect("rex do runs");
        assert!(
            out.status.success(),
            "{suite} failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
