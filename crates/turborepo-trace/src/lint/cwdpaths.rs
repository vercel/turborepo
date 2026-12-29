use anyhow::Result;

use super::{Ctx, Finding};

const RULE: &str = "cwd-path-explained";

pub(crate) fn explained(ctx: &Ctx<'_, '_>) -> Result<Vec<Finding>> {
    Ok(ctx
        .graph
        .cwd_dropped()
        .into_iter()
        .map(|d| Finding {
            rule: RULE,
            file: d.site,
            line: d.line,
            key: d.spec.clone(),
            message: format!(
                "`{}` is read relative to the working directory; from the repository root it \
                 names `{}` only if {}. It is taken to be written for {}/, from where it goes \
                 through {}/, and is not read from the root",
                d.spec, d.names, d.when, d.dir, d.at
            ),
            cost: None,
            fix: "Anchor the path to the file (`path.join(__dirname, …)`), or select with \
                  `--strict`, which reads it from the root as well."
                .to_owned(),
        })
        .collect())
}
