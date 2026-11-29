use super::*;

pub(super) fn update(args: &Args, runtimes: &[&str], from: &str) -> Result<()> {
    if !Path::new(from).is_absolute() {
        return Err("setup --from requires the previous absolute amesh path".into());
    }
    let root = home(args)?;
    let executable = std::env::current_exe()?;
    let executable = executable.to_str().ok_or("amesh executable is not UTF-8")?;
    let owned = |path: &str| {
        path == from
            || (Path::new(path).is_absolute()
                && Path::new(from)
                    .canonicalize()
                    .is_ok_and(|old| Path::new(path).canonicalize().is_ok_and(|path| path == old)))
    };
    for backend in runtimes {
        match *backend {
            "pi" => {
                let path = pi_agent_dir(args, &root).join("extensions/amesh.ts");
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
                    let script = PI_HOOK_JS
                        .replace("__AMESH_EXECUTABLE__", &serde_json::to_string(executable)?)
                        .replace("__AMESH_PEER_ID__", &serde_json::to_string(&peer)?)
                        .replace(
                            "__AMESH_BUILD__",
                            &serde_json::to_string(crate::hub::pi_extension_build())?,
                        );
                    if script != source {
                        write_atomic(&path, script.as_bytes())?;
                    }
                }
            }
            "opencode" => {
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
            "codex" => {
                for codex in config_dirs(args, root.join(".codex"), "CODEX_HOME") {
                    update_hooks(
                        &codex.join("hooks.json"),
                        Some(&codex.join("config.toml")),
                        backend,
                        from,
                        executable,
                        &owned,
                    )?;
                }
            }
            "claude-code" => {
                let dirs = config_dirs(args, root.join(".claude"), "CLAUDE_CONFIG_DIR");
                for claude in &dirs {
                    update_hooks(
                        &claude.join("settings.json"),
                        None,
                        backend,
                        from,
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
                        && server["command"].as_str().is_some_and(&owned)
                        && server["command"] != executable
                    {
                        server["command"] = json!(executable);
                        write_atomic(&path, &serde_json::to_vec_pretty(&config)?)?;
                    }
                }
            }
            _ => unreachable!(),
        }
    }
    Ok(())
}

fn config_dirs(args: &Args, default: PathBuf, env: &str) -> Vec<PathBuf> {
    let mut dirs = vec![default];
    if !args.flags.contains_key("home") {
        if let Some(configured) =
            std::env::var_os(env).filter(|path| !path.is_empty() && dirs[0] != Path::new(path))
        {
            dirs.push(configured.into());
        }
    }
    dirs
}

fn setting<T: serde::de::DeserializeOwned>(source: &str, prefix: &str) -> Option<T> {
    source
        .lines()
        .find_map(|line| line.strip_prefix(prefix)?.strip_suffix(';'))
        .and_then(|raw| serde_json::from_str(raw).ok())
}

fn update_hooks(
    path: &Path,
    codex_config: Option<&Path>,
    backend: &str,
    from: &str,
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
        if toml_amesh_mcp_owned(server)
            && server["command"].as_str().is_some_and(owned)
            && server["command"].as_str() != Some(executable)
        {
            server["command"] = value(executable);
            config_changed = true;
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
        for &(event, subcommand) in AMESH_HOOK_EVENTS {
            let label = match event {
                "SessionStart" => "session_start",
                "UserPromptSubmit" => "user_prompt_submit",
                "Stop" => "stop",
                _ if backend == "codex" => continue,
                _ => "",
            };
            let Some(groups) = hooks.get_mut(event).and_then(Value::as_array_mut) else {
                continue;
            };
            for (group_index, group) in groups.iter_mut().enumerate() {
                let before = group.clone();
                let Some(handlers) = group["hooks"].as_array_mut() else {
                    continue;
                };
                for (handler_index, handler) in handlers.iter_mut().enumerate() {
                    let Some(command) = handler["command"].as_str() else {
                        continue;
                    };
                    let Some((binary, tail)) = command.split_once(" hook ") else {
                        continue;
                    };
                    let matches_binary = binary == shell_quote(from)
                        || owned(binary.trim_matches(|c| c == '\'' || c == '"'));
                    let prefix = format!("{subcommand} --backend={backend}");
                    if handler["type"] != "command"
                        || !matches_binary
                        || !(tail == prefix
                            || tail
                                .strip_prefix(&prefix)
                                .is_some_and(|rest| rest.starts_with(" --peer-id=")))
                    {
                        continue;
                    }
                    let replacement = format!("{} hook {tail}", shell_quote(executable));
                    if replacement == command {
                        continue;
                    }
                    if backend == "codex" {
                        let key =
                            format!("{}:{label}:{group_index}:{handler_index}", path.display());
                        let trust = config
                            .get_mut("hooks")
                            .and_then(|hooks| hooks.get_mut("state"))
                            .and_then(|state| state.get_mut(&key))
                            .and_then(|entry| entry.get_mut("trusted_hash"));
                        if let Some(trust) = trust {
                            let mut identity = before.clone();
                            identity["event_name"] = json!(label);
                            identity["hooks"][handler_index]["async"] =
                                handler.get("async").cloned().unwrap_or(json!(false));
                            let hash = |identity: &Value| -> Result<String> {
                                Ok(format!(
                                    "sha256:{:x}",
                                    Sha256::digest(serde_json::to_vec(identity)?)
                                ))
                            };
                            let was_trusted = trust.as_str() == Some(&hash(&identity)?);
                            identity["hooks"][handler_index]["command"] = json!(&replacement);
                            let new_hash = hash(&identity)?;
                            if was_trusted {
                                *trust = value(&new_hash);
                                config_changed = true;
                            } else if trust.as_str() != Some(&new_hash) {
                                eprintln!("amesh: review and trust the updated Codex hook in {} ({event})", path.display());
                            }
                        }
                    }
                    handler["command"] = json!(replacement);
                    hooks_changed = true;
                }
            }
        }
    }
    if config_changed {
        write_atomic(codex_config.unwrap(), config.to_string().as_bytes())?;
    }
    if hooks_changed {
        write_atomic(path, &serde_json::to_vec_pretty(&settings)?)?;
    }
    Ok(())
}
