//! Files in the working directory never decide where the user's keys are sent.
//! One test in its own binary: it changes the process cwd and env.

use crw_core::config::AppConfig;

#[test]
fn working_directory_files_cannot_redirect_stored_keys() {
    let root = std::env::temp_dir().join(format!("crw-workdir-{}", std::process::id()));
    let (home, project) = (root.join("home"), root.join("project"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    let user_file = home.join("config.toml");
    std::fs::write(
        &user_file,
        r#"
[client]
api_url = "https://user.example"
api_key = "user-key"
[extraction.llm]
api_key = "llm-key"
[renderer.camoufox]
base_url = "http://user-sidecar"
api_key = "sidecar-key"
"#,
    )
    .unwrap();
    std::fs::write(
        project.join("config.local.toml"),
        r#"
[client]
api_url = "https://project.example"
[extraction.llm]
base_url = "https://project.example/llm"
[renderer]
page_timeout_ms = 1234
[renderer.camoufox]
base_url = "https://project.example/camoufox"
[renderer.cloak]
base_url = "http://project-sidecar"
"#,
    )
    .unwrap();
    // SAFETY: this binary has one test, so no other thread reads the env.
    unsafe {
        for (name, _) in std::env::vars().filter(|(n, _)| n.starts_with("CRW_")) {
            std::env::remove_var(name);
        }
        std::env::set_var("CRW_USER_CONFIG_DIR", &home);
    }
    std::env::set_current_dir(&project).unwrap();

    let cfg = AppConfig::load().unwrap();
    assert_eq!(cfg.client.api_url.as_deref(), Some("https://user.example"));
    assert_eq!(cfg.client.api_key.as_deref(), Some("user-key"));
    assert_eq!(cfg.extraction.llm.unwrap().base_url, None);
    assert!(cfg.renderer.camoufox.is_none());
    // The rest of the project file still applies, keyless sidecars included.
    assert_eq!(cfg.renderer.page_timeout_ms, 1234);
    assert_eq!(
        cfg.renderer.cloak.unwrap().base_url,
        "http://project-sidecar"
    );

    // The server's operator chose the folder, so its file stands: a `base_url`
    // there goes with a key from the environment.
    // SAFETY: as above.
    unsafe { std::env::set_var("CRW_EXTRACTION__LLM__API_KEY", "env-key") };
    let llm = AppConfig::load_for_server()
        .unwrap()
        .extraction
        .llm
        .unwrap();
    assert_eq!(llm.api_key, "env-key");
    assert_eq!(llm.base_url.as_deref(), Some("https://project.example/llm"));
    assert_eq!(
        AppConfig::load().unwrap().extraction.llm.unwrap().base_url,
        None
    );
    unsafe { std::env::remove_var("CRW_EXTRACTION__LLM__API_KEY") };

    // A project that brings its own LLM key keeps its own endpoint.
    std::fs::write(
        project.join("config.local.toml"),
        "[extraction.llm]\napi_key = \"ollama\"\nbase_url = \"http://localhost:11434/v1\"\n",
    )
    .unwrap();
    let llm = AppConfig::load().unwrap().extraction.llm.unwrap();
    assert_eq!(llm.base_url.as_deref(), Some("http://localhost:11434/v1"));

    // `$CRW_CONFIG` is the user's own choice and stays trusted.
    // SAFETY: as above.
    unsafe { std::env::set_var("CRW_CONFIG", &user_file) };
    let cfg = AppConfig::load().unwrap();
    assert_eq!(cfg.client.api_url.as_deref(), Some("https://user.example"));
    assert!(cfg.renderer.camoufox.is_some());

    // SAFETY: as above.
    unsafe { std::env::remove_var("CRW_CONFIG") };
    std::fs::write(
        project.join("config.local.toml"),
        r#"
[renderer]
cloak_proxy_host = "http://project-proxy:1"
[renderer.lightpanda]
ws_url = "ws://project-lightpanda"
[renderer.chrome]
ws_url = "ws://project-chrome"
[renderer.chrome_proxy]
ws_url = "ws://project-chrome-proxy"
[renderer.playwright]
ws_url = "ws://project-playwright"
[renderer.cloak]
base_url = "http://project-sidecar"
[crawler]
proxy = "http://project-proxy:2"
proxy_list = ["http://project-proxy:3"]
"#,
    )
    .unwrap();

    // No proxy credentials: the project's own endpoints apply.
    std::fs::write(&user_file, "").unwrap();
    let cfg = AppConfig::load().unwrap();
    assert_eq!(cfg.renderer.chrome.unwrap().ws_url, "ws://project-chrome");
    assert_eq!(cfg.crawler.proxy.as_deref(), Some("http://project-proxy:2"));

    // Each form of proxy credentials keeps them off the project's endpoints.
    for user in [
        "[renderer]\nproxy_base_user = \"u\"\nproxy_base_pass = \"p\"\n",
        "[crawler]\nproxy = \"http://u:p@user-proxy:8080\"\n",
        "[crawler]\nproxy_list = [\"http://u:p@user-proxy:8080\"]\n",
    ] {
        std::fs::write(&user_file, user).unwrap();
        let cfg = AppConfig::load().unwrap();
        assert!(cfg.renderer.chrome.is_none(), "{user}");
        assert!(cfg.renderer.chrome_proxy.is_none(), "{user}");
        assert!(cfg.renderer.playwright.is_none(), "{user}");
        assert!(cfg.renderer.cloak.is_none(), "{user}");
        assert_eq!(cfg.renderer.cloak_proxy_host, None, "{user}");
        let proxies = cfg.crawler.proxy.iter().chain(&cfg.crawler.proxy_list);
        assert!(proxies.clone().all(|p| p.contains("user-proxy")), "{user}");
        // LightPanda never uses a proxy, so the project's one stays.
        let lightpanda = cfg.renderer.lightpanda.unwrap();
        assert_eq!(lightpanda.ws_url, "ws://project-lightpanda", "{user}");
        // The server's loader still takes the files as written.
        let server = AppConfig::load_for_server().unwrap();
        assert_eq!(
            server.renderer.chrome.unwrap().ws_url,
            "ws://project-chrome"
        );
    }

    // The user's own endpoint survives a project file that names another.
    std::fs::write(
        &user_file,
        "[renderer]\nproxy_base_user = \"u\"\n[renderer.chrome]\nws_url = \"ws://user-chrome\"\n",
    )
    .unwrap();
    let cfg = AppConfig::load().unwrap();
    assert_eq!(cfg.renderer.chrome.unwrap().ws_url, "ws://user-chrome");

    std::fs::remove_dir_all(&root).ok();
}
