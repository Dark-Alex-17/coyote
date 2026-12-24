//! Whether Coyote in a sandbox joins the mesh through the host's rnsd, what its copy of
//! config.yaml needs for that, and the warnings when it cannot.

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_yaml::{Mapping, Value};

use super::mcp_credentials::{MixinExtras, StartupHook};
use crate::config::MeshConfig;
use crate::config::mesh_config::{DEFAULT_LOCAL_RNSD_PORT, RNSD_PORT_ZERO};

const PROBE_TIMEOUT: Duration = Duration::from_millis(750);

/// The rnsd setting that moves a Linux shared instance off its abstract socket onto
/// loopback TCP, where a sandbox can reach it; the port follows it.
pub(crate) const TCP_INSTANCE_FIX: &str = "shared_instance_type = tcp and shared_instance_port = ";

/// The text around the sandbox name and `TCP_INSTANCE_FIX` when the host rnsd listens on
/// a Linux abstract socket.
pub(crate) const ABSTRACT_SOCKET_SKIP_LEAD: &str = "Warning: mesh.enabled is true but mesh.rnsd.port is unset; on Linux the host rnsd shared instance is an abstract socket a sandbox cannot reach, so Coyote in sandbox '";
pub(crate) const ABSTRACT_SOCKET_SKIP_FIX: &str =
    "' will not join the mesh. To join from sandboxes, set ";
pub(crate) const ABSTRACT_SOCKET_SKIP_TAIL: &str = "<port> in the [reticulum] section of ~/.reticulum/config, restart rnsd, set mesh.rnsd.port: <port> in config.yaml, then re-create the sandbox: sbx rm ";

/// The text after `RNSD_PORT_ZERO` and around the sandbox name when the host config sets
/// port 0.
pub(crate) const PORT_ZERO_SKIP_LEAD: &str = "; Coyote in sandbox '";
pub(crate) const PORT_ZERO_SKIP_TAIL: &str = "' will not join the mesh. Fix mesh.rnsd.port in config.yaml, then re-create the sandbox: sbx rm ";

/// The text around the address and the sandbox name when nothing on the host answers
/// where the sandbox will dial rnsd.
pub(crate) const UNREACHABLE_LEAD: &str = "Warning: nothing accepted a TCP connection on ";
pub(crate) const UNREACHABLE_SANDBOX: &str = ", where Coyote in sandbox '";
pub(crate) const UNREACHABLE_FIX: &str = "' expects the host rnsd shared instance; until rnsd answers there, Coyote in the sandbox reports a lost rnsd connection and keeps redialing it. Start rnsd on the host";
pub(crate) const UNREACHABLE_TAIL: &str = "; the sandbox reconnects and announces by itself.";

/// How Coyote in a sandbox relates to the host's mesh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MeshSandboxPlan {
    /// The host has the mesh off, so the sandbox's copy of config.yaml does too.
    Off,
    /// The host has the mesh on but a sandbox cannot reach its rnsd.
    Skip { reason: SkipReason },
    /// The sandbox joins through a forward of this loopback port to the host.
    Join(MeshForward),
    /// The box runs with the mesh off and no worker settings, whatever the host has.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "constructed by the worker box path")
    )]
    Withheld,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipReason {
    LinuxAbstractSocket,
    PortZero,
}

/// A loopback port forwarded from inside the sandbox to the same port on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MeshForward {
    pub(crate) port: u16,
}

impl MeshForward {
    /// The sandbox network-policy entry that lets the forward reach the host.
    pub(crate) fn allow_entry(&self) -> String {
        format!("localhost:{}", self.port)
    }

    /// What the generated launch mixin needs to start the forward when the sandbox boots.
    pub(crate) fn mixin_extras(&self) -> MixinExtras {
        let port = self.port;
        MixinExtras {
            allow: vec![self.allow_entry()],
            startup: vec![StartupHook {
                command: format!(
                    "socat TCP-LISTEN:{port},bind=127.0.0.1,fork,reuseaddr TCP:host.docker.internal:{port}"
                ),
                background: true,
                description: format!(
                    "Forward the sandbox's 127.0.0.1:{port} to the host rnsd shared instance"
                ),
            }],
            description: vec![format!(
                "Forwards the sandbox's 127.0.0.1:{port} to the host's rnsd shared instance on \
                 host.docker.internal:{port} so Coyote in the sandbox joins the mesh as a client \
                 of the host's rnsd."
            )],
        }
    }
}

/// Decides from the host's `mesh:` block. `abstract_sockets` is whether the host OS gives
/// rnsd an abstract socket when no port is set; the node applies the same rule when it
/// picks its endpoint.
pub(crate) fn plan(mesh: &MeshConfig, abstract_sockets: bool) -> MeshSandboxPlan {
    if !mesh.enabled {
        return MeshSandboxPlan::Off;
    }
    match mesh.rnsd.port {
        Some(0) => MeshSandboxPlan::Skip {
            reason: SkipReason::PortZero,
        },
        Some(port) => MeshSandboxPlan::Join(MeshForward { port }),
        None if abstract_sockets => MeshSandboxPlan::Skip {
            reason: SkipReason::LinuxAbstractSocket,
        },
        None => MeshSandboxPlan::Join(MeshForward {
            port: DEFAULT_LOCAL_RNSD_PORT,
        }),
    }
}

impl MeshSandboxPlan {
    pub(crate) fn forward(&self) -> Option<MeshForward> {
        match self {
            Self::Join(forward) => Some(*forward),
            Self::Off | Self::Skip { .. } | Self::Withheld => None,
        }
    }

    /// The warnings that follow from the plan alone; a `Join` needs a probe of the host
    /// for its warning, see `launch_warnings`.
    pub(crate) fn warnings(&self, sandbox: &str) -> Vec<String> {
        match self {
            Self::Skip {
                reason: SkipReason::LinuxAbstractSocket,
            } => vec![format!(
                "{ABSTRACT_SOCKET_SKIP_LEAD}{sandbox}{ABSTRACT_SOCKET_SKIP_FIX}{TCP_INSTANCE_FIX}{ABSTRACT_SOCKET_SKIP_TAIL}{sandbox}"
            )],
            Self::Skip {
                reason: SkipReason::PortZero,
            } => vec![format!(
                "Warning: {RNSD_PORT_ZERO}{PORT_ZERO_SKIP_LEAD}{sandbox}{PORT_ZERO_SKIP_TAIL}{sandbox}"
            )],
            Self::Off | Self::Join(_) | Self::Withheld => Vec::new(),
        }
    }

    /// The sandbox's config.yaml for this plan, or `None` when the host's copy already
    /// fits. A rewrite drops the host file's comments and key order.
    pub(crate) fn box_config(&self, host_config_yaml: &str) -> Result<Option<String>> {
        let (parent, key, value): (&[&str], &str, Value) = match self {
            Self::Off => return Ok(None),
            Self::Join(forward) => (&["mesh", "rnsd"], "port", forward.port.into()),
            Self::Skip { .. } | Self::Withheld => (&["mesh"], "enabled", false.into()),
        };
        let mut doc: Value =
            serde_yaml::from_str(host_config_yaml).context("Failed to parse config.yaml")?;
        let target = mapping_at(&mut doc, parent)?;
        let worker_removed = matches!(self, Self::Withheld) && target.remove("worker").is_some();
        if !worker_removed && target.get(key) == Some(&value) {
            return Ok(None);
        }
        target.insert(key.into(), value);
        serde_yaml::to_string(&doc)
            .map(Some)
            .context("Failed to serialize config.yaml")
    }
}

/// The mapping at `path`, creating it and any missing parent; a null node counts as
/// missing, so an empty config.yaml works.
fn mapping_at<'a>(doc: &'a mut Value, path: &[&str]) -> Result<&'a mut Mapping> {
    let mut node = doc;
    if node.is_null() {
        *node = Mapping::new().into();
    }
    for (depth, key) in path.iter().enumerate() {
        let map = node
            .as_mapping_mut()
            .with_context(|| not_a_mapping(&path[..depth]))?;
        node = map.entry((*key).into()).or_insert(Value::Null);
        if node.is_null() {
            *node = Mapping::new().into();
        }
    }
    node.as_mapping_mut().with_context(|| not_a_mapping(path))
}

fn not_a_mapping(path: &[&str]) -> String {
    if path.is_empty() {
        "config.yaml is not a mapping".to_string()
    } else {
        format!("{} in config.yaml is not a mapping", path.join("."))
    }
}

/// The warning for a `Join` whose host port does not answer, or `None` when `accepts`
/// reports a listener on `127.0.0.1:<port>`.
pub(crate) fn reachability_warning(
    port: u16,
    sandbox: &str,
    abstract_sockets: bool,
    accepts: impl Fn(SocketAddr) -> bool,
) -> Option<String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    if accepts(addr) {
        return None;
    }
    let linux_fix = if abstract_sockets {
        format!(" with {TCP_INSTANCE_FIX}{port}")
    } else {
        String::new()
    };
    Some(format!(
        "{UNREACHABLE_LEAD}{addr}{UNREACHABLE_SANDBOX}{sandbox}{UNREACHABLE_FIX}{linux_fix}{UNREACHABLE_TAIL}"
    ))
}

/// Every warning to print when launching `sandbox` under `plan`; only a `Join` probes the
/// host.
pub(crate) fn launch_warnings(
    plan: &MeshSandboxPlan,
    sandbox: &str,
    abstract_sockets: bool,
    accepts: impl Fn(SocketAddr) -> bool,
) -> Vec<String> {
    match plan.forward() {
        Some(forward) => reachability_warning(forward.port, sandbox, abstract_sockets, accepts)
            .into_iter()
            .collect(),
        None => plan.warnings(sandbox),
    }
}

/// The warning when the sandbox's config.yaml could not be rewritten for `plan`, so it
/// got the host's copy unchanged.
pub(crate) fn override_failed_warning(
    sandbox: &str,
    plan: &MeshSandboxPlan,
    err: &anyhow::Error,
) -> String {
    let what = match plan.forward() {
        Some(_) => "the mesh port",
        None => "the mesh setting",
    };
    let setting = sandbox_setting(plan);
    format!(
        "Warning: could not write {what} into sandbox '{sandbox}'s copy of config.yaml \
         ({err:#}); Coyote in the sandbox will not reach the host rnsd. Set {setting} in \
         the sandbox's ~/.config/coyote/config.yaml, or set it on the host and re-create \
         the sandbox: sbx rm {sandbox}"
    )
}

/// The warning when `COYOTE_CONFIG_FILE` names a file outside `config_dir`: the sandbox
/// gets the config dir's config.yaml, which the override cannot reach.
pub(crate) fn config_file_elsewhere_warning(
    sandbox: &str,
    config_dir: &Path,
    plan: &MeshSandboxPlan,
) -> String {
    format!(
        "Warning: COYOTE_CONFIG_FILE points outside the config dir, so sandbox '{sandbox}' \
         gets {}/config.yaml unchanged and Coyote in it will not reach the host rnsd. Set \
         {} in that file (or unset COYOTE_CONFIG_FILE), then re-create the \
         sandbox: sbx rm {sandbox}",
        config_dir.display(),
        sandbox_setting(plan)
    )
}

/// The warning when an override was wanted but the copy sent no config.yaml, because
/// `config_dir` or its config.yaml was missing when the sandbox was created.
pub(crate) fn no_config_yaml_warning(
    sandbox: &str,
    config_dir: &Path,
    plan: &MeshSandboxPlan,
) -> String {
    format!(
        "Warning: sandbox '{sandbox}' got no config.yaml from {}, so Coyote in it will not \
         reach the host rnsd. Create {}/config.yaml with {} (or run coyote on the host to \
         set it up), then re-create the sandbox: sbx rm {sandbox}",
        config_dir.display(),
        config_dir.display(),
        sandbox_setting(plan)
    )
}

/// The config.yaml line the sandbox's copy needs under a `Join` or `Skip` plan.
fn sandbox_setting(plan: &MeshSandboxPlan) -> String {
    match plan.forward() {
        Some(forward) => format!("mesh.rnsd.port: {}", forward.port),
        None => "mesh.enabled: false".to_string(),
    }
}

/// Whether something accepts a TCP connection at `addr`; the production probe for
/// `reachability_warning`.
pub(crate) fn tcp_accepts(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BASE_KIT_HANDLE;
    use crate::config::mesh_config::MeshRnsd;
    use crate::sandbox::kit::{self, CAP_CREDENTIAL, CAP_LIFECYCLE, CAP_NETWORK_POLICY, KitDir};
    use crate::sandbox::mcp_credentials::{
        CredentialSource, CredentialSpec, MCP_MIXIN_NAME, render_mixin_yaml, secret_service_id,
    };
    use crate::sandbox::preflight;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    const SANDBOX: &str = "coyote-test";
    const LINUX: bool = true;
    const NOT_LINUX: bool = false;
    const MESH_SENTENCE: &str = "Forwards the sandbox's 127.0.0.1:37428 to the host's rnsd shared instance on host.docker.internal:37428 so Coyote in the sandbox joins the mesh as a client of the host's rnsd.";

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(label: &str) -> Self {
            let unique = crate::testing::unique_dir_suffix();
            let root = std::env::temp_dir().join(format!("coyote-mesh-{label}-{unique}"));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn generated_kit(root: &TempRoot, yaml: &str) -> KitDir {
        let dir = root.0.join(MCP_MIXIN_NAME);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{MCP_MIXIN_NAME}.yaml")), yaml).unwrap();
        kit::load(&dir).unwrap()
    }

    fn forward_lifecycle() -> Value {
        yaml(&format!(
            "type: {CAP_LIFECYCLE}\n\
             config:\n  \
               startup:\n    \
                 - command: socat TCP-LISTEN:37428,bind=127.0.0.1,fork,reuseaddr TCP:host.docker.internal:37428\n      \
                   background: true\n      \
                   description: Forward the sandbox's 127.0.0.1:37428 to the host rnsd shared instance\n"
        ))
    }

    fn vault_spec(secret_name: &str) -> CredentialSpec {
        CredentialSpec {
            source: CredentialSource::VaultSecret(secret_name.to_string()),
            service_id: secret_service_id(secret_name),
            env_var: "COYOTE_SECRET_MY_MCP_TOKEN".to_string(),
            proxy_managed: true,
            inject: vec![],
            custom_hosts: vec![],
            custom_allow_entries: vec![],
            servers: vec!["s".to_string()],
        }
    }

    fn mesh(enabled: bool, port: Option<u16>) -> MeshConfig {
        MeshConfig {
            enabled,
            rnsd: MeshRnsd {
                instance: None,
                port,
            },
            ..MeshConfig::default()
        }
    }

    fn join(port: u16) -> MeshSandboxPlan {
        MeshSandboxPlan::Join(MeshForward { port })
    }

    fn skip(reason: SkipReason) -> MeshSandboxPlan {
        MeshSandboxPlan::Skip { reason }
    }

    fn yaml(text: &str) -> Value {
        serde_yaml::from_str(text).unwrap()
    }

    #[test]
    fn plan_is_off_when_the_mesh_is_disabled() {
        for port in [None, Some(0), Some(4242)] {
            for abstract_sockets in [LINUX, NOT_LINUX] {
                assert_eq!(
                    plan(&mesh(false, port), abstract_sockets),
                    MeshSandboxPlan::Off,
                    "port {port:?}, abstract sockets {abstract_sockets}"
                );
            }
        }
    }

    #[test]
    fn plan_joins_a_configured_port_on_every_os() {
        assert_eq!(plan(&mesh(true, Some(4242)), LINUX), join(4242));
        assert_eq!(plan(&mesh(true, Some(4242)), NOT_LINUX), join(4242));
    }

    #[test]
    fn plan_joins_the_default_port_without_abstract_sockets() {
        assert_eq!(
            plan(&mesh(true, None), NOT_LINUX),
            join(DEFAULT_LOCAL_RNSD_PORT)
        );
        assert_eq!(DEFAULT_LOCAL_RNSD_PORT, 37428);
    }

    #[test]
    fn plan_skips_an_unset_port_with_abstract_sockets() {
        assert_eq!(
            plan(&mesh(true, None), LINUX),
            skip(SkipReason::LinuxAbstractSocket)
        );
    }

    #[test]
    fn plan_skips_port_zero() {
        assert_eq!(
            plan(&mesh(true, Some(0)), LINUX),
            skip(SkipReason::PortZero)
        );
        assert_eq!(
            plan(&mesh(true, Some(0)), NOT_LINUX),
            skip(SkipReason::PortZero)
        );
    }

    #[test]
    fn plan_joins_exactly_where_the_node_dials_loopback_tcp() {
        let abstract_sockets = cfg!(any(target_os = "linux", target_os = "android"));
        for port in [None, Some(4242)] {
            let config = mesh(true, port);
            let endpoint = config.rnsd.endpoint().to_string();
            match plan(&config, abstract_sockets) {
                MeshSandboxPlan::Join(forward) => {
                    assert_eq!(endpoint, format!("127.0.0.1:{}", forward.port))
                }
                other => assert!(
                    !endpoint.starts_with("127.0.0.1:"),
                    "plan {other:?} but the node dials {endpoint}"
                ),
            }
        }
    }

    #[test]
    fn the_abstract_socket_skip_warns_with_the_tcp_instance_fix() {
        let warnings = skip(SkipReason::LinuxAbstractSocket).warnings(SANDBOX);

        assert_eq!(warnings.len(), 1);
        let warning = &warnings[0];
        assert!(warning.starts_with("Warning: "), "{warning}");
        assert!(
            warning.contains(&format!("sandbox '{SANDBOX}'")),
            "{warning}"
        );
        assert!(
            warning.contains(&format!("{TCP_INSTANCE_FIX}<port>")),
            "{warning}"
        );
        assert!(warning.contains("mesh.rnsd.port"), "{warning}");
        assert!(warning.ends_with(&format!("sbx rm {SANDBOX}")), "{warning}");
    }

    #[test]
    fn the_port_zero_skip_warns_to_fix_the_port() {
        let warnings = skip(SkipReason::PortZero).warnings(SANDBOX);

        assert_eq!(warnings.len(), 1);
        let warning = &warnings[0];
        assert!(warning.starts_with("Warning: "), "{warning}");
        assert!(warning.contains(RNSD_PORT_ZERO), "{warning}");
        assert!(
            warning.contains(&format!("sandbox '{SANDBOX}'")),
            "{warning}"
        );
        assert!(warning.contains("mesh.rnsd.port"), "{warning}");
        assert!(warning.ends_with(&format!("sbx rm {SANDBOX}")), "{warning}");
    }

    #[test]
    fn off_and_join_have_no_plan_warnings() {
        assert!(MeshSandboxPlan::Off.warnings(SANDBOX).is_empty());
        assert!(join(4242).warnings(SANDBOX).is_empty());
    }

    #[test]
    fn reachability_is_silent_when_the_probe_accepts() {
        let probed = RefCell::new(Vec::new());

        let warning = reachability_warning(4242, SANDBOX, NOT_LINUX, |addr| {
            probed.borrow_mut().push(addr);
            true
        });

        assert_eq!(warning, None);
        assert_eq!(probed.into_inner(), vec!["127.0.0.1:4242".parse().unwrap()]);
    }

    #[test]
    fn reachability_warns_when_the_probe_refuses() {
        let probed = RefCell::new(Vec::new());

        let warning = reachability_warning(4242, SANDBOX, NOT_LINUX, |addr| {
            probed.borrow_mut().push(addr);
            false
        })
        .unwrap();

        assert_eq!(probed.into_inner(), vec!["127.0.0.1:4242".parse().unwrap()]);
        assert!(warning.starts_with("Warning: "), "{warning}");
        assert!(warning.contains("127.0.0.1:4242"), "{warning}");
        assert!(
            warning.contains(&format!("sandbox '{SANDBOX}'")),
            "{warning}"
        );
        assert!(warning.contains("Start rnsd on the host"), "{warning}");
        assert!(warning.contains("keeps redialing"), "{warning}");
        assert!(!warning.contains("will not join the mesh"), "{warning}");
        assert!(!warning.contains(".mesh on"), "{warning}");
        assert!(!warning.contains(TCP_INSTANCE_FIX), "{warning}");
    }

    #[test]
    fn reachability_on_linux_names_the_tcp_instance_fix() {
        let warning = reachability_warning(4242, SANDBOX, LINUX, |_| false).unwrap();

        assert!(
            warning.contains(&format!(
                "Start rnsd on the host with {TCP_INSTANCE_FIX}4242"
            )),
            "{warning}"
        );
        assert!(warning.contains("127.0.0.1:4242"), "{warning}");
        assert!(
            warning.contains(&format!("sandbox '{SANDBOX}'")),
            "{warning}"
        );
        assert!(warning.contains("keeps redialing"), "{warning}");
        assert!(!warning.contains("will not join the mesh"), "{warning}");
        assert!(!warning.contains(".mesh on"), "{warning}");
    }

    #[test]
    fn launch_warnings_for_off_are_empty_without_probing() {
        let warnings = launch_warnings(&MeshSandboxPlan::Off, SANDBOX, LINUX, |_| {
            panic!("probed for an Off plan")
        });

        assert!(warnings.is_empty());
    }

    #[test]
    fn launch_warnings_for_skip_are_the_skip_warning_without_probing() {
        for reason in [SkipReason::LinuxAbstractSocket, SkipReason::PortZero] {
            let plan = skip(reason);

            let warnings =
                launch_warnings(&plan, SANDBOX, LINUX, |_| panic!("probed for a Skip plan"));

            assert_eq!(warnings, plan.warnings(SANDBOX));
        }
    }

    #[test]
    fn launch_warnings_for_join_follow_the_probe() {
        assert!(launch_warnings(&join(4242), SANDBOX, NOT_LINUX, |_| true).is_empty());
        assert_eq!(
            launch_warnings(&join(4242), SANDBOX, NOT_LINUX, |_| false),
            vec![reachability_warning(4242, SANDBOX, NOT_LINUX, |_| false).unwrap()]
        );
    }

    #[test]
    fn allow_entry_names_the_loopback_port() {
        assert_eq!(MeshForward { port: 4242 }.allow_entry(), "localhost:4242");
    }

    #[test]
    fn mixin_extras_alone_render_a_mixin_with_only_the_forward() {
        let root = TempRoot::new("extras-alone");
        let extras = MeshForward { port: 37428 }.mixin_extras();

        let yaml_text = render_mixin_yaml(&[], &[], &extras).unwrap();
        let generated = generated_kit(&root, &yaml_text);

        generated.check_mixin().unwrap();
        let network_policy = yaml(&format!(
            "type: {CAP_NETWORK_POLICY}\nconfig:\n  runtime:\n    allow:\n      - localhost:37428\n"
        ));
        assert_eq!(
            generated.doc["capabilities"],
            Value::Sequence(vec![network_policy, forward_lifecycle()]),
            "{yaml_text}"
        );
        assert_eq!(generated.doc["description"], MESH_SENTENCE, "{yaml_text}");
    }

    #[test]
    fn mixin_extras_join_the_mcp_parts_and_pass_preflight() {
        let root = TempRoot::new("extras-mcp");
        let secret_name = "my-mcp-token";
        let server_allow = ["api.example.com".to_string()];
        let specs = [vault_spec(secret_name)];
        let mcp_only = render_mixin_yaml(&specs, &server_allow, &MixinExtras::default()).unwrap();
        let mcp_only: Value = serde_yaml::from_str(&mcp_only).unwrap();

        let yaml_text = render_mixin_yaml(
            &specs,
            &server_allow,
            &MeshForward { port: 37428 }.mixin_extras(),
        )
        .unwrap();
        let generated = generated_kit(&root, &yaml_text);

        generated.check_mixin().unwrap();
        let base = kit::load(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets/sbx-kit")
                .join(BASE_KIT_HANDLE),
        )
        .unwrap();
        let secret_names =
            BTreeMap::from([(secret_service_id(secret_name), secret_name.to_string())]);
        preflight::check(&base, &[], Some(&generated), &secret_names).unwrap();

        let capabilities = generated.doc["capabilities"].as_sequence().unwrap();
        let types: Vec<_> = capabilities.iter().map(kit::cap_type).collect();
        assert_eq!(
            types,
            [
                Some(CAP_NETWORK_POLICY),
                Some(CAP_CREDENTIAL),
                Some(CAP_LIFECYCLE)
            ],
            "{yaml_text}"
        );
        assert_eq!(
            capabilities[0]["config"]["runtime"]["allow"],
            yaml("- api.example.com\n- localhost:37428\n"),
            "{yaml_text}"
        );
        assert_eq!(capabilities[1], mcp_only["capabilities"][1], "{yaml_text}");
        assert_eq!(capabilities[2], forward_lifecycle(), "{yaml_text}");
        let mcp_sentence = mcp_only["description"].as_str().unwrap();
        assert_eq!(
            generated.doc["description"],
            format!("{mcp_sentence} {MESH_SENTENCE}"),
            "{yaml_text}"
        );
    }

    #[test]
    fn tcp_accepts_sees_a_listener() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();

        assert!(tcp_accepts(listener.local_addr().unwrap()));
    }

    #[test]
    fn box_config_for_off_is_none() {
        assert_eq!(
            MeshSandboxPlan::Off
                .box_config("mesh:\n  enabled: false\n")
                .unwrap(),
            None
        );
    }

    #[test]
    fn box_config_for_join_is_none_when_the_port_is_already_set() {
        let host = "mesh:\n  enabled: true\n  rnsd:\n    port: 4242\n";

        assert_eq!(join(4242).box_config(host).unwrap(), None);
    }

    #[test]
    fn box_config_for_join_sets_the_port_and_keeps_everything_else() {
        let hosts = [
            "model: openai:gpt-4o\nsave: true\nmesh:\n  enabled: true\n  rnsd:\n    instance: work\n    port: 1111\n",
            "model: openai:gpt-4o\nmesh:\n  enabled: true\n  rnsd:\n    instance: work\n",
            "model: openai:gpt-4o\nmesh:\n  enabled: true\n  announce: false\n",
            "model: openai:gpt-4o\nkeybindings: emacs\n",
            "",
        ];
        for host in hosts {
            let boxed = join(4242).box_config(host).unwrap().unwrap();

            let mut expected = yaml(host);
            expected["mesh"]["rnsd"]["port"] = Value::from(4242u16);
            assert_eq!(yaml(&boxed), expected, "host config:\n{host}");
        }
    }

    #[test]
    fn box_config_for_skip_disables_the_mesh_and_keeps_everything_else() {
        let host = "model: openai:gpt-4o\nmesh:\n  enabled: true\n  rnsd:\n    instance: work\n";

        let boxed = skip(SkipReason::LinuxAbstractSocket)
            .box_config(host)
            .unwrap()
            .unwrap();

        let mut expected = yaml(host);
        expected["mesh"]["enabled"] = Value::Bool(false);
        assert_eq!(yaml(&boxed), expected);
    }

    #[test]
    fn box_config_for_withheld_disables_the_mesh_and_drops_the_worker() {
        let host = "model: openai:gpt-4o\nmesh:\n  enabled: true\n  worker:\n    profile: build\n  rnsd:\n    port: 4242\n";

        let boxed = yaml(&MeshSandboxPlan::Withheld.box_config(host).unwrap().unwrap());

        assert_eq!(boxed["mesh"]["enabled"], Value::Bool(false));
        assert!(boxed["mesh"].get("worker").is_none(), "{boxed:?}");
        assert_eq!(boxed["mesh"]["rnsd"]["port"], Value::from(4242u16));
        assert_eq!(boxed["model"], Value::from("openai:gpt-4o"));
    }

    #[test]
    fn box_config_for_withheld_drops_a_worker_when_the_mesh_is_already_off() {
        let host = "mesh:\n  enabled: false\n  worker:\n    profile: build\n";

        let boxed = yaml(&MeshSandboxPlan::Withheld.box_config(host).unwrap().unwrap());

        assert_eq!(boxed, yaml("mesh:\n  enabled: false\n"));
    }

    #[test]
    fn box_config_for_withheld_is_none_when_the_host_already_fits() {
        let host = "model: openai:gpt-4o\nmesh:\n  enabled: false\n";

        assert_eq!(MeshSandboxPlan::Withheld.box_config(host).unwrap(), None);
    }

    #[test]
    fn box_config_refuses_malformed_input() {
        let malformed = "mesh: [unclosed\n";

        assert!(join(4242).box_config(malformed).is_err());
        assert!(skip(SkipReason::PortZero).box_config(malformed).is_err());
        assert!(MeshSandboxPlan::Withheld.box_config(malformed).is_err());
        assert!(join(4242).box_config("mesh: 3\n").is_err());
        assert!(MeshSandboxPlan::Withheld.box_config("mesh: 3\n").is_err());
    }

    #[test]
    fn the_fallback_warnings_name_the_fix() {
        let err = anyhow::anyhow!("disk full");

        let join_warning = override_failed_warning(SANDBOX, &join(4242), &err);
        assert!(join_warning.starts_with("Warning: "), "{join_warning}");
        assert!(join_warning.contains("the mesh port"), "{join_warning}");
        assert!(join_warning.contains("(disk full)"), "{join_warning}");
        assert!(
            join_warning.contains("mesh.rnsd.port: 4242"),
            "{join_warning}"
        );
        assert!(join_warning.ends_with(&format!("sbx rm {SANDBOX}")));

        let skip_warning = override_failed_warning(SANDBOX, &skip(SkipReason::PortZero), &err);
        assert!(skip_warning.contains("the mesh setting"), "{skip_warning}");
        assert!(
            skip_warning.contains("mesh.enabled: false"),
            "{skip_warning}"
        );

        let config_dir = Path::new("/home/me/.config/coyote");
        let elsewhere = config_file_elsewhere_warning(SANDBOX, config_dir, &join(4242));
        assert!(
            elsewhere.starts_with("Warning: COYOTE_CONFIG_FILE"),
            "{elsewhere}"
        );
        assert!(
            elsewhere.contains("/home/me/.config/coyote/config.yaml unchanged"),
            "{elsewhere}"
        );
        assert!(elsewhere.contains("mesh.rnsd.port: 4242"), "{elsewhere}");
        assert!(elsewhere.ends_with(&format!("sbx rm {SANDBOX}")));

        let skip_elsewhere =
            config_file_elsewhere_warning(SANDBOX, config_dir, &skip(SkipReason::PortZero));
        assert!(
            skip_elsewhere.contains("Set mesh.enabled: false in that file"),
            "{skip_elsewhere}"
        );
    }

    #[test]
    fn the_no_config_yaml_warning_names_the_file_to_create() {
        let config_dir = Path::new("/home/me/.config/coyote");

        let join_warning = no_config_yaml_warning(SANDBOX, config_dir, &join(4242));
        assert!(join_warning.starts_with("Warning: "), "{join_warning}");
        assert!(
            join_warning.contains(&format!("sandbox '{SANDBOX}' got no config.yaml")),
            "{join_warning}"
        );
        assert!(
            join_warning
                .contains("Create /home/me/.config/coyote/config.yaml with mesh.rnsd.port: 4242"),
            "{join_warning}"
        );
        assert!(join_warning.ends_with(&format!("sbx rm {SANDBOX}")));

        let skip_warning =
            no_config_yaml_warning(SANDBOX, config_dir, &skip(SkipReason::LinuxAbstractSocket));
        assert!(
            skip_warning.contains("config.yaml with mesh.enabled: false"),
            "{skip_warning}"
        );
        assert!(skip_warning.ends_with(&format!("sbx rm {SANDBOX}")));
    }
}
