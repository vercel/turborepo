use super::*;

#[derive(Debug, Clone)]
pub(super) struct GoPruneReplacement {
    pub(super) old_path: String,
    pub(super) old_version: Option<String>,
    pub(super) new_path: String,
    pub(super) new_version: Option<String>,
    pub(super) local_target: Option<String>,
}

#[derive(Debug)]
pub(super) struct GoPruneKnowledge {
    pub(super) domain: turborepo_repository::prune_knowledge::PruneDomainId,
    pub(super) go: String,
    pub(super) toolchain: Option<String>,
    pub(super) package_directories: HashMap<String, String>,
    pub(super) relationships: HashMap<String, Vec<String>>,
    pub(super) replacements: Vec<GoPruneReplacement>,
}

pub(super) fn go_work_token(value: &str) -> Result<String, Error> {
    if value
        .chars()
        .all(|character| !character.is_whitespace() && !matches!(character, '"' | '\\' | '`'))
    {
        Ok(value.to_string())
    } else {
        serde_json::to_string(value).map_err(Error::WorkspaceSerialize)
    }
}

pub(super) fn render_go_work(
    go: &str,
    toolchain: Option<&str>,
    directories: &[String],
    replacements: &[GoPruneReplacement],
) -> Result<String, Error> {
    let mut output = format!("go {}\n", go_work_token(go)?);
    if let Some(toolchain) = toolchain.filter(|toolchain| !toolchain.is_empty()) {
        output.push_str(&format!("\ntoolchain {}\n", go_work_token(toolchain)?));
    }
    output.push_str("\nuse (\n");
    for directory in directories {
        output.push_str(&format!(
            "\t{}\n",
            go_work_token(&format!("./{directory}"))?
        ));
    }
    output.push_str(")\n");
    if !replacements.is_empty() {
        output.push_str("\nreplace (\n");
        for replacement in replacements {
            output.push('\t');
            output.push_str(&go_work_token(&replacement.old_path)?);
            if let Some(version) = &replacement.old_version {
                output.push(' ');
                output.push_str(&go_work_token(version)?);
            }
            output.push_str(" => ");
            output.push_str(&go_work_token(&replacement.new_path)?);
            if let Some(version) = &replacement.new_version {
                output.push(' ');
                output.push_str(&go_work_token(version)?);
            }
            output.push('\n');
        }
        output.push_str(")\n");
    }
    Ok(output)
}

impl PruneDomain for GoPruneKnowledge {
    fn id(&self) -> &turborepo_repository::prune_knowledge::PruneDomainId {
        &self.domain
    }

    fn plan(
        &self,
        kept_packages: &[String],
        _options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, turborepo_repository::prune_knowledge::Error> {
        if kept_packages.is_empty() {
            return Ok(None);
        }
        let failed =
            |error: Error| turborepo_repository::prune_knowledge::Error::Failed(Box::new(error));
        let requested: HashSet<&str> = kept_packages.iter().map(String::as_str).collect();
        let mut retained: HashSet<String> = kept_packages.iter().cloned().collect();
        let mut pending = kept_packages.to_vec();
        while let Some(package) = pending.pop() {
            for dependency in self.relationships.get(&package).into_iter().flatten() {
                if retained.insert(dependency.clone()) {
                    pending.push(dependency.clone());
                }
            }
        }

        let mut retained_names = retained.into_iter().collect::<Vec<_>>();
        retained_names.sort();
        let mut directories = retained_names
            .iter()
            .filter_map(|name| self.package_directories.get(name).cloned())
            .collect::<Vec<_>>();
        directories.sort();
        directories.dedup();
        let replacements = self
            .replacements
            .iter()
            .filter(|replacement| {
                replacement
                    .local_target
                    .as_ref()
                    .is_none_or(|target| retained_names.binary_search(target).is_ok())
            })
            .cloned()
            .collect::<Vec<_>>();
        let go_work = render_go_work(
            &self.go,
            self.toolchain.as_deref(),
            &directories,
            &replacements,
        )
        .map_err(failed)?;
        let extra_packages = retained_names
            .iter()
            .filter(|name| !requested.contains(name.as_str()))
            .cloned()
            .collect();
        let mut copies = vec![turborepo_repository::prune_knowledge::PruneCopy::new(
            GO_WORK_SUM,
            PruneFileTarget::Project,
        )];
        copies.extend(directories.iter().map(|directory| {
            turborepo_repository::prune_knowledge::PruneCopy::new(
                format!("{directory}/{GO_SUM}"),
                PruneFileTarget::Project,
            )
        }));

        Ok(Some(PrunePlan {
            extra_packages,
            files: vec![PruneFile::text(GO_WORK, go_work, PruneFileTarget::Project)],
            copies,
            patches: Vec::new(),
        }))
    }
}
