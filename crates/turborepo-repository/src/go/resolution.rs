use super::{discovery::*, *};



pub(super) fn module_identity(module: &GoListModule) -> ExternalPackageIdentity {
    fn describe(module: &GoListModule) -> String {
        format!(
            "path={};version={};sum={};go_mod_sum={}",
            module.path, module.version, module.sum, module.go_mod_sum
        )
    }

    let mut version = describe(module);
    if let Some(replacement) = module.replace.as_deref() {
        version.push_str(";replace=");
        version.push_str(&describe(replacement));
    }
    ExternalPackageIdentity::new(module.path.clone(), version).with_human_name(module.path.clone())
}

pub(super) fn external_resolutions(
    graph: &str,
    modules: &[GoModule],
    listed: &[GoListModule],
    toolchain: &ExternalPackageIdentity,
) -> Result<Vec<PackageResolution>, Error> {
    let internal: HashSet<&str> = modules
        .iter()
        .map(|module| module.module_path.as_str())
        .collect();
    let mut by_reference = HashMap::new();
    let mut selected_references = HashMap::new();
    for module in listed.iter().filter(|module| !module.main) {
        let identity = module_identity(module);
        selected_references.insert(
            module.path.as_str(),
            format!("{}@{}", module.path, module.version),
        );
        by_reference.insert(module.path.clone(), identity.clone());
        if !module.version.is_empty() {
            by_reference.insert(format!("{}@{}", module.path, module.version), identity);
        }
    }

    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
    for line in graph.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (from, to) = line
            .split_once(' ')
            .ok_or_else(|| Error::MalformedModGraphLine {
                line: line.to_string(),
            })?;
        adjacency.entry(from).or_default().push(to);
    }

    let mut resolutions = Vec::with_capacity(modules.len() + 1);
    let mut aggregate = HashSet::new();
    for module in modules {
        let mut identities = HashSet::from([toolchain.clone()]);
        let mut pending = vec![module.module_path.as_str()];
        let mut seen = HashSet::new();
        while let Some(node) = pending.pop() {
            if !seen.insert(node) {
                continue;
            }
            for dependency in adjacency.get(node).into_iter().flatten() {
                let path = module_path_without_version(dependency);
                if internal.contains(path) {
                    pending.push(path);
                    continue;
                }
                if matches!(path, "go" | "toolchain") {
                    continue;
                }
                let identity = by_reference
                    .get(*dependency)
                    .or_else(|| by_reference.get(path))
                    .ok_or_else(|| Error::UnknownResolutionModule {
                        module: (*dependency).to_string(),
                    })?
                    .clone();
                // All workspace consumers build the MVS-selected version,
                // not the historical version written in their require line.
                if let Some(selected) = selected_references.get(path) {
                    pending.push(selected.as_str());
                }
                aggregate.insert(identity.clone());
                identities.insert(identity);
            }
        }
        resolutions.push(PackageResolution::new(module.package_name(), identities));
    }
    aggregate.insert(toolchain.clone());
    resolutions.push(PackageResolution::new(GO_WORKSPACE_NAME, aggregate));
    Ok(resolutions)
}

