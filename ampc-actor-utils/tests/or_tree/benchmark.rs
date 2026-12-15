use eyre::{ensure, Result, WrapErr};

fn setting(name: &str, default: &str) -> Result<String> {
    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(std::env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error).wrap_err_with(|| format!("cannot read {name}")),
    }
}

pub fn gallery_settings() -> Result<(Vec<usize>, usize)> {
    let sizes = setting("OR_TREE_ROWS", "0,100,128,129,257")?
        .split(',')
        .map(|n| n.trim().parse::<usize>())
        .collect::<Result<Vec<_>, _>>()
        .wrap_err("OR_TREE_ROWS must be a comma-separated list of nonnegative integers")?;
    let samples: usize = setting("OR_TREE_SAMPLES", "101")?
        .parse()
        .wrap_err("OR_TREE_SAMPLES must be a positive integer")?;
    ensure!(samples > 0, "OR_TREE_SAMPLES must be positive");
    Ok((sizes, samples))
}
