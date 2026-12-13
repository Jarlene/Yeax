//! Prepare an independent checkout without stashing or touching the source index.
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_workflow::host::HostError;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

fn failure(error: impl std::fmt::Display) -> HostError {
    HostError::Failed(format!("workflow worktree: {error}"))
}

fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .kill_on_drop(true);
    command
}

async fn checked(command: &mut Command) -> Result<Vec<u8>, HostError> {
    let output = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .map_err(failure)?
        .map_err(failure)?;
    if !output.status.success() {
        return Err(failure(String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(output.stdout)
}

pub(super) async fn prepare(
    source: &Path,
    destination: &Path,
    fs: &FileSystemSandboxPolicy,
    resume: bool,
) -> Result<PathBuf, HostError> {
    let repo = codex_git_utils::repository_identity(source)
        .ok_or_else(|| failure("invalid Git checkout"))?;
    let child_cwd = destination.join(&repo.relative_cwd);
    let metadata = repo.common_dir.join("worktrees");
    if !fs.can_write_local_path_with_cwd(destination, source)
        || !fs.can_write_local_path_with_cwd(metadata.as_path(), source)
        || !fs.has_full_disk_read_access()
    {
        return Err(HostError::Unsupported(
            "worktree isolation requires checkout read access and writable worktree metadata"
                .into(),
        ));
    }
    if resume {
        if destination.is_symlink()
            || !destination.join(".git").is_file()
            || codex_git_utils::repository_identity(destination).is_none_or(|old| {
                old.common_dir != repo.common_dir || !old.relative_cwd.as_os_str().is_empty()
            })
        {
            return Err(failure("the original isolated checkout is unavailable"));
        }
        super::super::persist::ensure_within(destination, &child_cwd).map_err(failure)?;
        if !child_cwd.is_dir() {
            return Err(failure(
                "the original isolated working directory is unavailable",
            ));
        }
        return Ok(repo.relative_cwd);
    }
    if destination.try_exists().map_err(failure)? || destination.is_symlink() {
        return Err(failure("checkout destination already exists"));
    }
    // Snapshot the current checkout (which can itself be a linked worktree),
    // including changes outside the directory where the workflow was started.
    let root = codex_git_utils::get_git_repo_root(&source.canonicalize().map_err(failure)?)
        .ok_or_else(|| failure("invalid Git checkout"))?;
    let source = root.as_path();
    let head = checked(git(source).args(["rev-parse", "--verify", "HEAD"])).await?;
    let head = std::str::from_utf8(&head).map_err(failure)?.trim();
    let files = checked(git(source).args([
        "ls-files",
        "-z",
        "--others",
        "--exclude-standard",
        "--exclude=.workflow-*/",
        "--",
        ".",
    ]))
    .await?;
    let patch = tempfile::NamedTempFile::new().map_err(failure)?;
    let mut output = std::ffi::OsString::from("--output=");
    output.push(patch.path());
    checked(
        git(source)
            .args([
                "diff",
                "--binary",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
            ])
            .arg(output)
            .args([head, "--", "."]),
    )
    .await?;
    checked(
        git(source)
            .args(["worktree", "add", "--detach"])
            .arg(destination)
            .arg(head),
    )
    .await?;
    let copied = async {
        if patch.as_file().metadata().map_err(failure)?.len() > 0 {
            checked(
                git(destination)
                    .args(["apply", "--binary", "--whitespace=nowarn"])
                    .arg(patch.path()),
            )
            .await?;
        }
        for file in files.split(|b| *b == 0).filter(|path| !path.is_empty()) {
            let path = Path::new(std::str::from_utf8(file).map_err(failure)?);
            if !path
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_)))
            {
                return Err(failure("invalid untracked path"));
            }
            let src = source.join(path);
            let dst = destination.join(path);
            if !tokio::fs::symlink_metadata(&src)
                .await
                .map_err(failure)?
                .is_file()
            {
                continue;
            }
            super::super::persist::ensure_within(source, &src).map_err(failure)?;
            super::super::persist::ensure_within(destination, &dst).map_err(failure)?;
            if let Some(parent) = dst.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(failure)?;
            }
            let mut input = tokio::fs::File::open(src).await.map_err(failure)?;
            let mut output = tokio::fs::File::create_new(dst).await.map_err(failure)?;
            tokio::io::copy(&mut input, &mut output)
                .await
                .map_err(failure)?;
            output
                .set_permissions(input.metadata().await.map_err(failure)?.permissions())
                .await
                .map_err(failure)?;
        }
        // Git does not preserve empty directories.
        super::super::persist::ensure_within(destination, &child_cwd).map_err(failure)?;
        tokio::fs::create_dir_all(child_cwd)
            .await
            .map_err(failure)?;
        Ok(repo.relative_cwd)
    }
    .await;
    if copied.is_err() {
        // Only remove the new, unpublished checkout created by this invocation.
        let _ = checked(
            git(source)
                .args(["worktree", "remove", "--force"])
                .arg(destination),
        )
        .await;
    }
    copied
}
