use super::*;

pub(super) fn update(args: &Args, runtimes: &[Backend], from: &str) -> Result<()> {
    if !Path::new(from).is_absolute() {
        return Err("setup --from requires the previous absolute amesh path".into());
    }
    let root = home(args)?;
    let runtimes = validate_host_paths(args, &root, runtimes)?;
    if runtimes.contains(&Backend::Codex) {
        for profile in config_dirs(
            codex_default_profile(args, &root),
            codex_configured_profile(args),
        ) {
            crate::sys::path_text(&profile.join("hooks.json"), "CODEX_HOME / --home")?;
        }
    }
    let executable = std::env::current_exe()?;
    let executable = crate::sys::path_text(&executable, "executable path")?;
    let owned = |path: &str| {
        path == from
            || (Path::new(path).is_absolute()
                && crate::sys::canonical(from)
                    .is_ok_and(|old| crate::sys::canonical(path).is_ok_and(|path| path == old)))
    };
    for &backend in runtimes {
        match backend {
            Backend::Pi => {
                let dir = pi_agent_dir(args, &root)?;
                let path = dir.join("extensions/amesh.ts");
                let source = read_optional(&path)?;
                if !source.contains(AMESH_PI_HOOK_MARK) {
                    continue;
                }
                let Some(old) = setting::<String>(&source, "const executable = ") else {
                    continue;
                };
                if owned(&old) {
                    let peer = setting::<Option<String>>(&source, "const peerId = ")
                        .ok_or("could not read the installed Pi peerId")?;
                    let script = render_pi_hook(executable, peer.as_deref(), &dir)?;
                    if script != source {
                        write_atomic(&path, script.as_bytes())?;
                    }
                }
            }
            Backend::OpenCode => {
                let directory = opencode_dir(args, &root)?.join("plugins");
                for path in [
                    directory.join("amesh/server.js"),
                    directory.join("amesh.js"),
                ] {
                    let source = read_optional(&path)?;
                    if source.starts_with(AMESH_OPENCODE_HOOK_MARK)
                        && setting::<String>(&source, "const executable = ")
                            .is_some_and(|path| owned(&path))
                    {
                        let paths = opencode_plugin_paths(&directory)?;
                        for other in [&paths[0], &paths[1]] {
                            let installed = read_optional(other)?;
                            if !installed.is_empty()
                                && !setting::<String>(&installed, "const executable = ")
                                    .is_some_and(|path| owned(&path) || path == executable)
                            {
                                return Err(format!(
                                    "{} belongs to another OpenCode installation",
                                    other.display()
                                )
                                .into());
                            }
                        }
                        let bind = setting::<String>(&source, "const configuredBind = ")
                            .ok_or("could not read the installed OpenCode bind")?;
                        write_opencode_plugin(&paths, executable, &bind)?;
                        break;
                    }
                }
            }
            Backend::Codex => {
                for codex in config_dirs(
                    codex_default_profile(args, &root),
                    codex_configured_profile(args),
                )
                .into_iter()
                .rev()
                {
                    update_hooks(
                        &codex.join("hooks.json"),
                        Some(&codex.join("config.toml")),
                        backend,
                        executable,
                        &owned,
                    )?;
                }
            }
            Backend::ClaudeCode => {
                let dirs = config_dirs(
                    root.join(".claude"),
                    configured_profile(args, "CLAUDE_CONFIG_DIR"),
                );
                for claude in &dirs {
                    update_hooks(
                        &claude.join("settings.json"),
                        None,
                        backend,
                        executable,
                        &owned,
                    )?;
                }
                for path in std::iter::once(root.join(".claude.json"))
                    .chain(dirs.iter().map(|dir| dir.join(".claude.json")))
                {
                    let source = read_optional(&path)?;
                    if source.is_empty() {
                        continue;
                    }
                    let mut config: Value = serde_json::from_str(&source)?;
                    let server = &mut config["mcpServers"]["amesh"];
                    if json_amesh_mcp_owned(server)
                        && server["command"].as_str().is_some_and(owned)
                        && server["command"] != executable
                    {
                        server["command"] = json!(executable);
                        write_atomic(&path, &serde_json::to_vec_pretty(&config)?)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn config_dirs(default: PathBuf, configured: Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = vec![default];
    if let Some(configured) = configured.filter(|path| *path != dirs[0]) {
        dirs.push(configured);
    }
    dirs
}

pub(super) fn setting<T: serde::de::DeserializeOwned>(source: &str, prefix: &str) -> Option<T> {
    source
        .lines()
        .find_map(|line| line.strip_prefix(prefix)?.strip_suffix(';'))
        .and_then(|raw| serde_json::from_str(raw).ok())
}

pub(super) fn update_hooks(
    path: &Path,
    codex_config: Option<&Path>,
    backend: Backend,
    executable: &str,
    owned: &impl Fn(&str) -> bool,
) -> Result<()> {
    let mut config = if let Some(config_path) = codex_config {
        read_optional(config_path)?.parse::<DocumentMut>()?
    } else {
        DocumentMut::new()
    };
    let mut config_changed = false;
    if let Some(server) = config
        .get_mut("mcp_servers")
        .and_then(|servers| servers.get_mut("amesh"))
    {
        if toml_amesh_mcp_owned(server) && server["command"].as_str().is_some_and(owned) {
            if server["command"].as_str() != Some(executable) {
                server["command"] = value(executable);
                config_changed = true;
            }
            /* an upgrade in place runs setup --from too, so an entry an earlier amesh wrote
            learns the name here */
            config_changed |= forward_codex_home(server);
        }
    }
    let source = read_optional(path)?;
    let mut hooks_changed = false;
    let mut settings: Value = if source.is_empty() {
        json!({})
    } else {
        serde_json::from_str(&source)?
    };
    if let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) {
        if backend == Backend::ClaudeCode {
            hooks_changed |= add_failure_hook(hooks, executable, owned)?;
        }
        for &(event, subcommand) in AMESH_HOOK_EVENTS {
            let label = match codex_label(event) {
                Some(label) => label,
                None if backend == Backend::Codex => continue,
                None => "",
            };
            let Some(groups) = hooks.get_mut(event).and_then(Value::as_array_mut) else {
                continue;
            };
            for (group_index, group) in groups.iter_mut().enumerate() {
                let before = group.clone();
                /* an installed Codex SessionStart hook learns the compact source here, where a
                fresh setup already writes it */
                let mut trigger = SessionStartTrigger::Absent;
                if backend == Backend::Codex && event == "SessionStart" {
                    trigger = take_compact_source(group, owned);
                    match trigger {
                        SessionStartTrigger::Changed => hooks_changed = true,
                        SessionStartTrigger::Shared => eprintln!(
                            "amesh: {}: the {event} group also holds a hook of another program or another amesh install, so its trigger keeps the sources it had; run amesh setup {backend} to give amesh's hook a group of its own",
                            crate::sys::unprefixed(path.to_path_buf()).display()
                        ),
                        SessionStartTrigger::Custom => eprintln!(
                            "amesh: {}: the {event} trigger is not one amesh wrote, so it was left as it is; run amesh setup {backend} to write amesh's own trigger",
                            crate::sys::unprefixed(path.to_path_buf()).display()
                        ),
                        _ => {}
                    }
                }
                let mut touched = matches!(trigger, SessionStartTrigger::Changed);
                let mut moved = vec![false; group["hooks"].as_array().map_or(0, Vec::len)];
                if let Some(handlers) = group["hooks"].as_array_mut() {
                    for (handler_index, handler) in handlers.iter_mut().enumerate() {
                        let Some(next) = hook_line::moved(
                            handler, subcommand, subcommand, backend, owned, executable,
                        )?
                        else {
                            continue;
                        };
                        *handler = next;
                        hooks_changed = true;
                        touched = true;
                        moved[handler_index] = true;
                    }
                }
                if backend != Backend::Codex || !touched {
                    continue;
                }
                /* a trust record follows both the program and the trigger: only one that named
                the earlier handler in the earlier group is rewritten, so a reviewer's own
                change is never replaced by amesh's idea of it. A handler this upgrade neither
                moved nor handed a new trigger keeps its record as it is, which is what a group
                shared with another installation of amesh comes down to */
                let earlier = before["hooks"].as_array().cloned().unwrap_or_default();
                let handlers = group["hooks"].as_array().cloned().unwrap_or_default();
                let changed_trigger = matches!(trigger, SessionStartTrigger::Changed);
                for (handler_index, handler) in handlers.iter().enumerate() {
                    if !changed_trigger && !moved.get(handler_index).copied().unwrap_or(false) {
                        continue;
                    }
                    if !hook_line::is_amesh(handler, subcommand, backend) {
                        continue;
                    }
                    let key = format!("{}:{label}:{group_index}:{handler_index}", path.display());
                    let trust = config
                        .get_mut("hooks")
                        .and_then(|hooks| hooks.get_mut("state"))
                        .and_then(|state| state.get_mut(&key))
                        .and_then(|entry| entry.get_mut("trusted_hash"));
                    let Some(trust) = trust else {
                        continue;
                    };
                    let was_trusted = earlier.get(handler_index).is_some_and(|handler| {
                        codex_trust_hash(&before, handler, label)
                            .is_ok_and(|hash| trust.as_str() == Some(&hash))
                    });
                    let new_hash = codex_trust_hash(group, handler, label)?;
                    if was_trusted {
                        *trust = value(&new_hash);
                        config_changed = true;
                    } else if trust.as_str() != Some(&new_hash) {
                        eprintln!(
                            "amesh: review and trust the updated Codex hook in {} ({event})",
                            crate::sys::unprefixed(path.to_path_buf()).display()
                        );
                    }
                }
            }
        }
    }
    let mut files = Vec::new();
    if config_changed {
        files.push((
            codex_config.unwrap().to_path_buf(),
            config.to_string().into_bytes(),
        ));
    }
    if hooks_changed {
        files.push((path.to_path_buf(), serde_json::to_vec_pretty(&settings)?));
    }
    write_together(&files)
}

/* a Claude profile an earlier amesh set up learns the hook for a failed turn from its stop hook */
fn add_failure_hook(
    hooks: &mut serde_json::Map<String, Value>,
    executable: &str,
    owned: &impl Fn(&str) -> bool,
) -> Result<bool> {
    let backend = Backend::ClaudeCode;
    let handlers = |event: &str| -> Vec<Value> {
        let groups = hooks.get(event).and_then(Value::as_array);
        let handlers = groups
            .into_iter()
            .flatten()
            .filter_map(|group| group["hooks"].as_array());
        handlers.flatten().cloned().collect()
    };
    let known = |handler: &Value| hook_line::is_amesh(handler, "failure", backend);
    if handlers("StopFailure").iter().any(known) {
        return Ok(false);
    }
    for stop in handlers("Stop") {
        if let Some(failure) =
            hook_line::moved(&stop, "stop", "failure", backend, owned, executable)?
        {
            let groups = hooks.entry("StopFailure").or_insert_with(|| json!([]));
            if let Some(groups) = groups.as_array_mut() {
                groups.push(json!({"matcher": CLAUDE_FAILURES, "hooks": [failure]}));
                return Ok(true);
            }
        }
    }
    Ok(false)
}
