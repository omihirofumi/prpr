use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

use crate::model::{ChangedFile, PullRequest, Side};

/// How a review workspace differs from the pull request head it was created for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drift {
    /// The working copy is no longer a direct child of the PR head.
    Revision,
    /// The working copy has changes that are not part of the pull request.
    LocalChanges,
}

/// Where review checkouts and the Jujutsu repositories behind them are kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locations {
    /// Holds the repositories, and the checkouts unless `checkouts` moves them.
    pub root: PathBuf,
    /// Holds the checkouts instead of `root`, as `<repo>-pr-<number>`.
    pub checkouts: Option<PathBuf>,
    /// The user's own Jujutsu repository, which new checkouts join as workspaces instead of one under `root`.
    pub repository: Option<PathBuf>,
}

/// Returns the review workspace for the PR head, creating it when missing, and refuses one that
/// no longer matches that head.
pub fn prepare(pr: &PullRequest, locations: &Locations) -> Result<PathBuf> {
    prepare_from_remote(pr, locations, &github_remote(pr))
}

/// Returns the review workspace for the PR head, creating it when missing, even if it has since
/// drifted from that head.
pub fn ensure_exists(pr: &PullRequest, locations: &Locations) -> Result<PathBuf> {
    ensure_exists_from_remote(pr, locations, &github_remote(pr))
}

fn github_remote(pr: &PullRequest) -> OsString {
    format!("https://github.com/{}", pr.id.repo).into()
}

fn prepare_from_remote(pr: &PullRequest, locations: &Locations, remote: &OsStr) -> Result<PathBuf> {
    let workspace = ensure_exists_from_remote(pr, locations, remote)?;
    let git_dir = git_dir(&workspace)?;
    // Only the editor reads the diff base, so a workspace opened for its files alone goes without it.
    if output(git(&git_dir).args(["cat-file", "-e", &format!("{}^{{commit}}", pr.base_sha)]))
        .is_err()
    {
        run(git(&git_dir)
            .args(["fetch", "--quiet", "--no-tags"])
            .arg(remote)
            .arg(&pr.base_sha))
        .context("Cannot fetch the diff's base revision")?;
    }
    validate_workspace(pr, &workspace)?;
    Ok(workspace)
}

fn ensure_exists_from_remote(
    pr: &PullRequest,
    locations: &Locations,
    remote: &OsStr,
) -> Result<PathBuf> {
    validate_pr(pr)?;
    let root = &locations.root;
    fs::create_dir_all(root).context("Cannot create the review workspace directory")?;
    let root = root.canonicalize()?;
    let repository = pr.id.repo.rsplit('/').next().unwrap_or(&pr.id.repo);
    let folder = format!("{repository}-pr-{}", pr.id.number);
    let exists = match &locations.checkouts {
        Some(directory) => directory.join(&folder),
        None => root.join("workspaces").join(&folder),
    }
    .exists();

    let (base, workspace) = if exists {
        let (base, workspace) = checkout_path(locations, &root, &folder)?;
        let head = owned_head(pr, &workspace)?;
        // A workspace stays in the repository it was created in, whichever one new workspaces join now.
        let git_dir = git_dir(&workspace)?;
        fetch_reviewed(
            pr,
            &git_dir,
            remote,
            &head_reference(&git_dir, pr.id.number),
        )?;
        import(&workspace)?;
        follow_head(pr, &workspace, &head)?;
        (base, workspace)
    } else {
        let name = format!("pr-{}", pr.id.number);
        let repository = match &locations.repository {
            Some(repository) => {
                release_name(repository, &name)?;
                // A remote-tracking ref adds no local branch to the user's repository.
                let reference = format!("refs/remotes/prpr/pr-{}", pr.id.number);
                fetch_reviewed(pr, &git_dir(repository)?, remote, &reference)?;
                repository.clone()
            }
            None => {
                let store = isolated_store(pr, &root, remote)?;
                let reference = format!("refs/heads/prpr-{}", pr.id.number);
                fetch_reviewed(pr, &git_dir(&store)?, remote, &reference)?;
                let registered = run(jj(Some(&store)).args(["workspace", "list"]))?;
                // The repository keeps listing a workspace whose directory was deleted and refuses to add that name again.
                if registered
                    .lines()
                    .any(|line| line.split(':').next() == Some(&name))
                {
                    run(jj(Some(&store)).args(["workspace", "forget", &name]))?;
                }
                store
            }
        };
        import(&repository)?;
        let (base, workspace) = checkout_path(locations, &root, &folder)?;
        run(jj(Some(&repository))
            .args([
                "workspace",
                "add",
                "--no-colocate",
                "--name",
                &name,
                "-r",
                &pr.head_sha,
            ])
            .arg(&workspace))?;
        pin(pr, &workspace)?;
        (base, workspace)
    };
    ensure_contained(&base, &workspace)?;
    Ok(workspace)
}

/// Returns the directory that holds the checkouts, created when missing, and the checkout's path in it.
fn checkout_path(locations: &Locations, root: &Path, folder: &str) -> Result<(PathBuf, PathBuf)> {
    let (base, relative) = match &locations.checkouts {
        Some(directory) => {
            fs::create_dir_all(directory)
                .context("Cannot create the review workspace directory")?;
            (directory.canonicalize()?, PathBuf::new())
        }
        None => (root.to_path_buf(), PathBuf::from("workspaces")),
    };
    let workspace = create_directories(&base, &relative)?.join(folder);
    reject_symlinks(&base, &relative.join(folder))?;
    Ok((base, workspace))
}

/// Returns the Jujutsu repository prpr keeps for the PR's repository, created when missing.
fn isolated_store(pr: &PullRequest, root: &Path, remote: &OsStr) -> Result<PathBuf> {
    let store = root.join("repos").join(&pr.id.repo);
    create_directories(root, Path::new("repos").join(&pr.id.repo).parent().unwrap())?;
    reject_symlinks(root, store.strip_prefix(root)?)?;
    if !store.join(".jj").exists() {
        ensure!(
            !store.exists(),
            "{} already exists and is not a Jujutsu repository",
            store.display()
        );
        run(jj(None).args(["git", "init", "--no-colocate"]).arg(&store))?;
    }
    ensure_contained(root, &store)?;
    reject_symlinks(&store, Path::new(".jj"))?;
    let remotes = run(jj(Some(&store)).args(["git", "remote", "list"]))?;
    let operation = if remotes
        .lines()
        .any(|line| line.split_whitespace().next() == Some("origin"))
    {
        "set-url"
    } else {
        "add"
    };
    run(jj(Some(&store))
        .args(["git", "remote", operation, "origin"])
        .arg(remote))?;
    Ok(store)
}

/// Makes a workspace name available in the user's repository, where only a workspace whose directory is gone may be forgotten.
fn release_name(repository: &Path, name: &str) -> Result<()> {
    let listed = run(jj(Some(repository)).args([
        "workspace",
        "list",
        "--ignore-working-copy",
        "-T",
        "name ++ \"\\t\" ++ if(root, root) ++ \"\\n\"",
    ]))?;
    let Some((_, directory)) = listed
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(listed, _)| *listed == name)
    else {
        return Ok(());
    };
    ensure!(
        !directory.is_empty() && !Path::new(directory).exists(),
        "{} already has a workspace named {name}; rename it or run `jj workspace forget {name}` so prpr can create its own",
        repository.display()
    );
    run(jj(Some(repository)).args(["workspace", "forget", name]))?;
    Ok(())
}

/// Fetches the PR head and refuses one that moved since the review was loaded.
fn fetch_reviewed(pr: &PullRequest, git_dir: &Path, remote: &OsStr, reference: &str) -> Result<()> {
    ensure!(
        fetch_head(git_dir, remote, pr.id.number, reference)? == pr.head_sha,
        "The pull request changed since it was loaded; refresh before checking out"
    );
    Ok(())
}

/// The ref that tracks the PR head in the repository behind an existing workspace.
fn head_reference(git_dir: &Path, number: u64) -> String {
    let isolated = format!("refs/heads/prpr-{number}");
    if output(git(git_dir).args(["rev-parse", "--verify", "--quiet", &isolated])).is_ok() {
        isolated
    } else {
        format!("refs/remotes/prpr/pr-{number}")
    }
}

const PIN: &str = ".jj/prpr-pin";

fn pin_label(pr: &PullRequest) -> String {
    format!("{} #{}", pr.id.repo, pr.id.number)
}

/// Records which pull request a workspace belongs to and the head it was positioned on, so a later run can tell its own untouched workspace from another repository's or one the user moved.
fn pin(pr: &PullRequest, workspace: &Path) -> Result<()> {
    write_pin(workspace, &pin_label(pr), &pr.head_sha)
}

fn write_pin(workspace: &Path, label: &str, head: &str) -> Result<()> {
    reject_symlinks(workspace, Path::new(PIN))?;
    fs::write(workspace.join(PIN), format!("{label} {head}"))?;
    Ok(())
}

/// Fetches the pull request's current head into the repository and returns its commit.
fn fetch_head(git_dir: &Path, remote: &OsStr, number: u64, reference: &str) -> Result<String> {
    let mut fetch = git(git_dir);
    fetch
        .args(["fetch", "--quiet", "--no-tags"])
        .arg(remote)
        .arg(format!("+refs/pull/{number}/head:{reference}"));
    run(&mut fetch)
        .context("Cannot fetch the pull request; check gh authentication and repository access")?;
    Ok(run(git(git_dir).args(["rev-parse", reference]))?
        .trim()
        .to_owned())
}

fn import(repository: &Path) -> Result<()> {
    // A force push leaves the old head unreachable, and abandoning it would rebase a workspace still checked out on it.
    run(jj(Some(repository)).args([
        "--config",
        "git.abandon-unreachable-commits=false",
        "git",
        "import",
    ]))?;
    Ok(())
}

fn pinned(workspace: &Path) -> Result<Option<(String, String)>> {
    reject_symlinks(workspace, Path::new(PIN))?;
    let text = match fs::read_to_string(workspace.join(PIN)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(text
        .trim()
        .rsplit_once(' ')
        .map(|(label, head)| (label.to_owned(), head.to_owned())))
}

/// What `sync` did to a review workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Synced {
    /// The pull request the workspace belongs to, as `owner/repo #number`.
    pub label: String,
    /// The PR head the workspace was on before.
    pub from: String,
    /// The PR's current head.
    pub to: String,
    pub new_commits: usize,
    /// The rebase left conflicts for the user to resolve.
    pub conflicted: bool,
}

/// Moves the review workspace containing `directory` onto its pull request's current head.
pub fn sync(directory: &Path, rebase: bool) -> Result<Synced> {
    sync_from_remote(directory, rebase, None)
}

fn sync_from_remote(directory: &Path, rebase: bool, remote: Option<&OsStr>) -> Result<Synced> {
    const OUTSIDE: &str =
        "This directory is not a prpr review workspace; open one with S on a pull request";
    let workspace = PathBuf::from(
        run(jj(Some(directory)).args(["workspace", "root"]))
            .context(OUTSIDE)?
            .trim(),
    );
    reject_unsafe_workspace(&workspace)?;
    let Some((label, from)) = pinned(&workspace)? else {
        bail!(OUTSIDE);
    };
    let (repository, number) = label
        .rsplit_once(" #")
        .and_then(|(repository, number)| Some((repository, number.parse::<u64>().ok()?)))
        .context("Cannot read which pull request this review workspace belongs to")?;
    validate_repository(repository)?;
    let github = OsString::from(format!("https://github.com/{repository}"));
    let git_dir = git_dir(&workspace)?;
    let to = fetch_head(
        &git_dir,
        remote.unwrap_or(&github),
        number,
        &head_reference(&git_dir, number),
    )?;
    import(&workspace)?;

    let parent = working_copy_parent(&workspace)?;
    let mut conflicted = false;
    if parent != to {
        if from == parent && !has_local_changes(&workspace)? {
            run(jj(Some(&workspace)).args(["new", &to]))?;
        } else if rebase {
            ensure!(
                !revisions(&workspace, &format!("{from} & ::@"))?.is_empty(),
                "This workspace no longer builds on the commit prpr checked out; move it with jj"
            );
            run(jj(Some(&workspace)).args([
                "rebase",
                "-s",
                &format!("roots({from}..@)"),
                "-d",
                &to,
            ]))?;
            conflicted = !revisions(&workspace, &format!("({to}..@) & conflicts()"))?.is_empty();
        } else if from == parent {
            bail!(
                "This workspace has local changes; run `prpr sync --rebase` to keep them on the new head"
            );
        } else {
            bail!(
                "This workspace was moved off the commit prpr checked out; run `prpr sync --rebase` to carry its commits to the new head"
            );
        }
    }
    write_pin(&workspace, &label, &to)?;
    let new_commits = revisions(&workspace, &format!("{from}..{to}"))?.len();
    if parent != to {
        abandon_superseded(&workspace, &from)?;
    }
    Ok(Synced {
        label,
        from,
        to,
        new_commits,
        conflicted,
    })
}

fn revisions(workspace: &Path, revset: &str) -> Result<Vec<String>> {
    Ok(run(jj(Some(workspace)).args([
        "log",
        "--no-graph",
        "-r",
        revset,
        "-T",
        "commit_id ++ \"\\n\"",
    ]))?
    .lines()
    .map(str::to_owned)
    .collect())
}

/// Returns the head a workspace was last positioned on, refusing a directory that is not this PR's workspace.
fn owned_head(pr: &PullRequest, workspace: &Path) -> Result<String> {
    reject_unsafe_workspace(workspace)?;
    let Some((label, head)) = pinned(workspace)? else {
        bail!(
            "The review workspace directory was not created by prpr; remove {} to let prpr create it again",
            workspace.display()
        );
    };
    ensure!(
        label == pin_label(pr),
        "The review workspace name is taken by {label}; remove {} before reviewing {}",
        workspace.display(),
        pin_label(pr)
    );
    Ok(head)
}

/// Moves a workspace that is still on `head`, where it was last positioned, without local changes, onto the PR's current head.
fn follow_head(pr: &PullRequest, workspace: &Path, head: &str) -> Result<()> {
    let parent = working_copy_parent(workspace)?;
    if parent == pr.head_sha {
        if head != pr.head_sha {
            pin(pr, workspace)?;
        }
    } else if head == parent && !has_local_changes(workspace)? {
        run(jj(Some(workspace)).args(["new", &pr.head_sha]))?;
        pin(pr, workspace)?;
        abandon_superseded(workspace, head)?;
    }
    Ok(())
}

/// Abandons the commits of a PR head that a force push replaced, unless a bookmark, a tag, or other work still needs them.
fn abandon_superseded(workspace: &Path, head: &str) -> Result<()> {
    let superseded = revisions(
        workspace,
        &format!(
            "(mutable() & ::{head} & ::visible_heads()) ~ ::((visible_heads() ~ {head}) | bookmarks() | remote_bookmarks() | tags())"
        ),
    )?;
    if !superseded.is_empty() {
        run(jj(Some(workspace)).arg("abandon").args(&superseded))?;
    }
    Ok(())
}

/// Puts the PR head in the repository prpr was launched from, so tools that read the working
/// tree see the reviewed code; returns what was done for the status line.
pub fn checkout_here(pr: &PullRequest, repository: &Path) -> Result<String> {
    checkout_here_from_remote(pr, repository, &github_remote(pr))
}

fn checkout_here_from_remote(
    pr: &PullRequest,
    repository: &Path,
    remote: &OsStr,
) -> Result<String> {
    validate_pr(pr)?;
    let jujutsu = repository.join(".jj").is_dir();
    let git_dir = if jujutsu {
        git_dir(repository)?
    } else {
        let changes = run(Command::new("git").arg("-C").arg(repository).args([
            "status",
            "--porcelain",
            "--untracked-files=no",
        ]))?;
        ensure!(
            changes.trim().is_empty(),
            "Commit or stash the changes in {} before checking out PR #{}",
            repository.display(),
            pr.id.number
        );
        PathBuf::from(
            run(Command::new("git")
                .arg("-C")
                .arg(repository)
                .args(["rev-parse", "--absolute-git-dir"]))?
            .trim(),
        )
    };
    // A remote-tracking ref adds no local branch, and Jujutsu shows it as an immutable bookmark.
    let reference = format!("refs/remotes/prpr/pr-{}", pr.id.number);
    run(git(&git_dir)
        .args(["fetch", "--quiet", "--no-tags"])
        .arg(remote)
        .arg(format!("+refs/pull/{}/head:{reference}", pr.id.number)))
    .context("Cannot fetch the pull request; check gh authentication and repository access")?;
    ensure!(
        run(git(&git_dir).args(["rev-parse", &reference]))?.trim() == pr.head_sha,
        "The pull request changed since it was loaded; refresh before checking out"
    );
    let short = &pr.head_sha[..12];
    if jujutsu {
        run(jj(Some(repository)).args(["git", "import"]))?;
        run(jj(Some(repository)).args(["new", &pr.head_sha]))?;
        return Ok(format!(
            "Checked out PR #{} as a new change on pr-{}@prpr ({short}) in {}",
            pr.id.number,
            pr.id.number,
            repository.display()
        ));
    }
    run(Command::new("git").arg("-C").arg(repository).args([
        "switch",
        "--detach",
        "--quiet",
        &pr.head_sha,
    ]))?;
    Ok(format!(
        "Checked out PR #{} (detached at {short}) in {}",
        pr.id.number,
        repository.display()
    ))
}

pub fn editor_location(
    pr: &PullRequest,
    file: &ChangedFile,
    side: &Side,
    line: u32,
    workspace: &Path,
) -> Result<PathBuf> {
    validate_pr(pr)?;
    ensure!(
        line > 0,
        "Choose a numbered diff line before opening the editor"
    );
    validate_workspace(pr, workspace)?;
    let relative = match side {
        Side::Left => file.previous_filename.as_deref().unwrap_or(&file.filename),
        Side::Right => &file.filename,
    };
    validate_path(relative)?;
    if *side == Side::Right {
        let path = workspace.join(relative);
        reject_symlinks(workspace, Path::new(relative))?;
        ensure!(
            path.is_file(),
            "The selected file does not exist at the PR head"
        );
        ensure_contained(workspace, &path)?;
        return Ok(path.canonicalize()?);
    }

    let fileset = format!("root-file:{}", serde_json::to_string(relative)?);
    let bytes =
        output(jj(Some(workspace)).args(["file", "show", "-r", &pr.base_sha, "--", &fileset]))?;
    let snapshot_root = create_directories(
        workspace,
        &Path::new(".jj").join("prpr-base").join(&pr.base_sha),
    )?;
    let snapshot = snapshot_root.join(relative);
    create_directories(&snapshot_root, Path::new(relative).parent().unwrap())?;
    reject_symlinks(&snapshot_root, Path::new(relative))?;
    if snapshot.exists() {
        ensure!(
            fs::read(&snapshot)? == bytes,
            "The saved base snapshot was modified; remove {} and retry",
            snapshot.display()
        );
    } else {
        let mut destination = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&snapshot)?;
        destination.write_all(&bytes)?;
        let mut permissions = destination.metadata()?.permissions();
        permissions.set_readonly(true);
        destination.set_permissions(permissions)?;
    }
    Ok(snapshot.canonicalize()?)
}

fn validate_workspace(pr: &PullRequest, workspace: &Path) -> Result<()> {
    match drift(pr, workspace)? {
        None => Ok(()),
        Some(Drift::Revision) => bail!(
            "The review workspace is on a different revision; its contents were preserved at {}",
            workspace.display()
        ),
        Some(Drift::LocalChanges) => bail!(
            "The review workspace has local changes; its contents were preserved at {}. Save or move those changes before opening the reviewed revision",
            workspace.display()
        ),
    }
}

pub fn drift(pr: &PullRequest, workspace: &Path) -> Result<Option<Drift>> {
    reject_unsafe_workspace(workspace)?;
    if has_local_changes(workspace)? {
        return Ok(Some(Drift::LocalChanges));
    }
    Ok((working_copy_parent(workspace)? != pr.head_sha).then_some(Drift::Revision))
}

fn reject_unsafe_workspace(workspace: &Path) -> Result<()> {
    ensure!(
        !fs::symlink_metadata(workspace)?.file_type().is_symlink(),
        "Refusing a symlink as the review workspace"
    );
    reject_symlinks(workspace, Path::new(".jj"))
}

fn working_copy_parent(workspace: &Path) -> Result<String> {
    Ok(run(jj(Some(workspace)).args([
        "log",
        "--no-graph",
        "-r",
        "@-",
        "-T",
        "commit_id ++ \"\\n\"",
    ]))?
    .trim()
    .to_owned())
}

fn has_local_changes(workspace: &Path) -> Result<bool> {
    Ok(
        !run(jj(Some(workspace)).args(["diff", "--summary", "-r", "@"]))?
            .trim()
            .is_empty(),
    )
}

fn validate_pr(pr: &PullRequest) -> Result<()> {
    validate_repository(&pr.id.repo)?;
    ensure!(pr.id.number > 0, "Pull request numbers must be positive");
    for sha in [&pr.head_sha, &pr.base_sha] {
        ensure!(
            (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "Expected a full commit SHA"
        );
    }
    Ok(())
}

fn validate_repository(repository: &str) -> Result<()> {
    let parts = repository.split('/').collect::<Vec<_>>();
    ensure!(
        parts.len() == 2
            && parts.iter().all(|part| {
                !part.is_empty()
                    && *part != "."
                    && *part != ".."
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            }),
        "Expected a repository in OWNER/REPO form"
    );
    Ok(())
}

fn validate_path(path: &str) -> Result<()> {
    ensure!(!path.is_empty(), "The selected file has no path");
    ensure!(
        Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_))),
        "The selected file path must stay inside its repository"
    );
    ensure!(
        !path.contains('\0'),
        "The selected file path contains a NUL byte"
    );
    Ok(())
}

fn ensure_contained(root: &Path, path: &Path) -> Result<()> {
    ensure!(
        path.canonicalize()?.starts_with(root.canonicalize()?),
        "The selected path escapes the review workspace"
    );
    Ok(())
}

fn create_directories(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut current = root.canonicalize()?;
    for component in relative.components() {
        ensure!(
            matches!(component, Component::Normal(_)),
            "Directory paths must stay inside the review cache"
        );
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "Refusing a symlink or non-directory in the review cache: {}",
                current.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir(&current)?,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(current)
}

fn reject_symlinks(root: &Path, relative: &Path) -> Result<()> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => ensure!(
                !metadata.file_type().is_symlink(),
                "Cannot open a symlink as reviewed source code: {}",
                current.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn jj(repository: Option<&Path>) -> Command {
    let mut command = Command::new("jj");
    command.args(["--no-pager", "--color=never"]);
    if let Some(repository) = repository {
        command.current_dir(repository);
    }
    command.stdin(Stdio::null());
    command
}

fn git(git_dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("--git-dir").arg(git_dir);
    command.args([
        "-c",
        "credential.helper=",
        "-c",
        "credential.helper=!gh auth git-credential",
    ]);
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1");
    command.stdin(Stdio::null());
    command
}

fn git_dir(repository: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(
        run(jj(Some(repository)).args(["git", "root"]))?.trim(),
    ))
}

fn run(command: &mut Command) -> Result<String> {
    String::from_utf8(output(command)?).context("A command returned invalid UTF-8")
}

pub(crate) fn output(command: &mut Command) -> Result<Vec<u8>> {
    let name = command.get_program().to_string_lossy().into_owned();
    let result = bounded_output(command, Duration::from_secs(120))?;
    if !result.status.success() {
        bail!(
            "{name} failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    Ok(result.stdout)
}

fn bounded_output(command: &mut Command, timeout: Duration) -> Result<Output> {
    let name = command.get_program().to_string_lossy().into_owned();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Cannot run {name}; ensure it is installed"))?;
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let started = Instant::now();
    let mut out = None;
    let mut err = None;
    loop {
        for (receiver, destination) in [(&stdout, &mut out), (&stderr, &mut err)] {
            if destination.is_none() {
                match receiver.try_recv() {
                    Ok(Ok(bytes)) => *destination = Some(bytes),
                    Ok(Err(error)) => {
                        terminate(&mut child);
                        return Err(error).with_context(|| format!("Cannot read {name} output"));
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        terminate(&mut child);
                        bail!("Cannot read {name} output: reader stopped unexpectedly");
                    }
                }
            }
        }
        match child.try_wait() {
            Ok(Some(status)) if out.is_some() && err.is_some() => {
                return Ok(Output {
                    status,
                    stdout: out.unwrap(),
                    stderr: err.unwrap(),
                });
            }
            Ok(_) => {}
            Err(error) => {
                terminate(&mut child);
                return Err(error).with_context(|| format!("Cannot wait for {name}"));
            }
        }
        if started.elapsed() >= timeout {
            terminate(&mut child);
            bail!(
                "{name} timed out after {:.1} seconds; retry when the connection is available",
                timeout.as_secs_f64()
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn drain(reader: impl Read + Send + 'static) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        const MAX_OUTPUT: u64 = 64 * 1024 * 1024;
        let mut bytes = Vec::new();
        let result = reader
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut bytes)
            .and_then(|_| {
                if bytes.len() as u64 > MAX_OUTPUT {
                    Err(std::io::Error::other("Command output exceeded 64 MiB"))
                } else {
                    Ok(bytes)
                }
            });
        let _ = sender.send(result);
    });
    receiver
}

fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PrId;
    use tempfile::TempDir;

    struct Fixture {
        _directory: TempDir,
        source: PathBuf,
        root: PathBuf,
        pr: PullRequest,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let source = directory.path().join("source");
            fs::create_dir(&source).unwrap();
            fixture_git(&source, &["init", "--initial-branch=main"]);
            fixture_git(&source, &["config", "user.name", "Review Test"]);
            fixture_git(&source, &["config", "user.email", "review@example.test"]);
            fs::write(source.join("old(name).rs"), "base source\n").unwrap();
            fs::create_dir(source.join("nested")).unwrap();
            fs::write(source.join("nested/base.rs"), "nested base source\n").unwrap();
            fixture_git(&source, &["add", "."]);
            fixture_git(&source, &["commit", "-m", "Create the diff base"]);
            let base_sha = fixture_git(&source, &["rev-parse", "HEAD"]);
            fs::rename(source.join("old(name).rs"), source.join("new name.rs")).unwrap();
            fs::write(source.join("new name.rs"), "reviewed source\n").unwrap();
            fixture_git(&source, &["add", "."]);
            fixture_git(&source, &["commit", "-m", "Provide a PR head for review"]);
            let head_sha = fixture_git(&source, &["rev-parse", "HEAD"]);
            fixture_git(&source, &["update-ref", "refs/pull/42/head", "HEAD"]);
            let pr = PullRequest {
                id: PrId {
                    repo: "test-org/review-fixture".into(),
                    number: 42,
                },
                title: "Fixture".into(),
                body: String::new(),
                url: "https://github.com/test-org/review-fixture/pull/42".into(),
                author: "test-user".into(),
                head_sha,
                base_sha,
                draft: false,
            };
            let root = directory.path().join("reviews");
            Self {
                _directory: directory,
                source,
                root,
                pr,
            }
        }
    }

    impl Fixture {
        fn locations(&self) -> Locations {
            Locations {
                root: self.root.clone(),
                checkouts: None,
                repository: None,
            }
        }

        /// Commits the source tree as the PR's new head and returns the PR at that head.
        fn push(&self, message: &str) -> PullRequest {
            fixture_git(&self.source, &["add", "."]);
            fixture_git(&self.source, &["commit", "-m", message]);
            fixture_git(&self.source, &["update-ref", "refs/pull/42/head", "HEAD"]);
            PullRequest {
                head_sha: fixture_git(&self.source, &["rev-parse", "HEAD"]),
                ..self.pr.clone()
            }
        }
    }

    fn fixture_git(directory: &Path, args: &[&str]) -> String {
        run(Command::new("git").current_dir(directory).args(args))
            .unwrap()
            .trim()
            .into()
    }

    #[test]
    fn prepares_a_pinned_workspace_and_preserves_existing_work() {
        let fixture = Fixture::new();
        fs::write(fixture.source.join("new name.rs"), "ongoing local work\n").unwrap();
        let workspace = prepare_from_remote(
            &fixture.pr,
            &fixture.locations(),
            fixture.source.as_os_str(),
        )
        .unwrap();
        let remotes = run(jj(Some(&workspace)).args(["git", "remote", "list"])).unwrap();
        assert!(
            remotes.lines().any(|line| line.starts_with("origin ")
                && line.contains(fixture.source.to_str().unwrap()))
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "reviewed source\n"
        );
        assert_eq!(
            fs::read_to_string(fixture.source.join("new name.rs")).unwrap(),
            "ongoing local work\n"
        );
        assert_eq!(
            fixture_git(&fixture.source, &["rev-parse", "HEAD"]),
            fixture.pr.head_sha
        );
        assert_eq!(
            prepare_from_remote(
                &fixture.pr,
                &fixture.locations(),
                fixture.source.as_os_str()
            )
            .unwrap(),
            workspace
        );

        let file = ChangedFile {
            filename: "new name.rs".into(),
            previous_filename: Some("old(name).rs".into()),
            status: "renamed".into(),
            additions: 1,
            deletions: 1,
            patch: None,
        };
        let right = editor_location(&fixture.pr, &file, &Side::Right, 1, &workspace).unwrap();
        assert_eq!(fs::read_to_string(right).unwrap(), "reviewed source\n");
        let left = editor_location(&fixture.pr, &file, &Side::Left, 1, &workspace).unwrap();
        assert_eq!(fs::read_to_string(&left).unwrap(), "base source\n");
        assert!(fs::metadata(left).unwrap().permissions().readonly());

        fs::write(workspace.join("new name.rs"), "local review edit\n").unwrap();
        let error = prepare_from_remote(
            &fixture.pr,
            &fixture.locations(),
            fixture.source.as_os_str(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("local changes"));
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "local review edit\n"
        );
        assert!(editor_location(&fixture.pr, &file, &Side::Right, 1, &workspace).is_err());
    }

    #[test]
    fn an_edited_workspace_can_still_be_located_but_not_prepared() {
        let fixture = Fixture::new();
        let workspace = ensure_exists_from_remote(
            &fixture.pr,
            &fixture.locations(),
            fixture.source.as_os_str(),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "reviewed source\n"
        );

        fs::write(workspace.join("new name.rs"), "local review edit\n").unwrap();
        assert_eq!(
            ensure_exists_from_remote(
                &fixture.pr,
                &fixture.locations(),
                fixture.source.as_os_str()
            )
            .unwrap(),
            workspace
        );
        assert!(
            prepare_from_remote(
                &fixture.pr,
                &fixture.locations(),
                fixture.source.as_os_str()
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "local review edit\n"
        );
    }

    #[test]
    fn drift_tells_local_changes_from_a_moved_revision() {
        let fixture = Fixture::new();
        let workspace = ensure_exists_from_remote(
            &fixture.pr,
            &fixture.locations(),
            fixture.source.as_os_str(),
        )
        .unwrap();
        assert_eq!(drift(&fixture.pr, &workspace).unwrap(), None);

        fs::write(workspace.join("new name.rs"), "local review edit\n").unwrap();
        assert_eq!(
            drift(&fixture.pr, &workspace).unwrap(),
            Some(Drift::LocalChanges)
        );

        run(jj(Some(&workspace)).args(["new"])).unwrap();
        assert_eq!(
            drift(&fixture.pr, &workspace).unwrap(),
            Some(Drift::Revision)
        );
    }

    #[test]
    fn one_workspace_per_pr_follows_new_commits_and_keeps_ignored_files() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        fs::write(fixture.source.join(".gitignore"), "build/\n").unwrap();
        let first = fixture.push("Ignore build output");
        let workspace = prepare_from_remote(&first, &fixture.locations(), remote).unwrap();
        assert_eq!(
            workspace,
            fixture
                .root
                .canonicalize()
                .unwrap()
                .join("workspaces/review-fixture-pr-42")
        );
        fs::create_dir(workspace.join("build")).unwrap();
        fs::write(workspace.join("build/cache"), "kept\n").unwrap();
        assert_eq!(drift(&first, &workspace).unwrap(), None);

        fs::write(fixture.source.join("new name.rs"), "second push\n").unwrap();
        let second = fixture.push("Push again");
        assert_eq!(
            prepare_from_remote(&second, &fixture.locations(), remote).unwrap(),
            workspace
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "second push\n"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("build/cache")).unwrap(),
            "kept\n"
        );
        assert_eq!(drift(&second, &workspace).unwrap(), None);
    }

    #[test]
    fn a_force_pushed_pr_moves_the_untouched_workspace_to_the_new_head() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let workspace = prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();

        fixture_git(&fixture.source, &["reset", "--hard", &fixture.pr.base_sha]);
        fs::write(fixture.source.join("old(name).rs"), "rewritten history\n").unwrap();
        let rewritten = fixture.push("Rewrite the PR");
        assert_eq!(
            prepare_from_remote(&rewritten, &fixture.locations(), remote).unwrap(),
            workspace
        );
        assert_eq!(
            fs::read_to_string(workspace.join("old(name).rs")).unwrap(),
            "rewritten history\n"
        );
        assert!(!workspace.join("new name.rs").exists());
        assert_eq!(drift(&rewritten, &workspace).unwrap(), None);
    }

    #[test]
    fn an_edited_workspace_stays_put_when_the_pr_gets_new_commits() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let workspace = prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();
        fs::write(workspace.join("new name.rs"), "local review edit\n").unwrap();

        fs::write(fixture.source.join("new name.rs"), "second push\n").unwrap();
        let second = fixture.push("Push again");
        let error = prepare_from_remote(&second, &fixture.locations(), remote).unwrap_err();
        assert!(error.to_string().contains("local changes"));
        assert_eq!(
            ensure_exists_from_remote(&second, &fixture.locations(), remote).unwrap(),
            workspace
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "local review edit\n"
        );
        assert_eq!(
            drift(&second, &workspace).unwrap(),
            Some(Drift::LocalChanges)
        );
    }

    #[test]
    fn only_a_workspace_prepared_for_the_editor_needs_the_diff_base() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let unknown_base = PullRequest {
            base_sha: "f".repeat(40),
            ..fixture.pr.clone()
        };
        let workspace =
            ensure_exists_from_remote(&unknown_base, &fixture.locations(), remote).unwrap();
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "reviewed source\n"
        );
        let error = prepare_from_remote(&unknown_base, &fixture.locations(), remote).unwrap_err();
        assert!(error.to_string().contains("diff's base"), "{error}");
        assert_eq!(
            prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap(),
            workspace
        );
    }

    #[test]
    fn a_deleted_workspace_is_created_again() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let workspace = prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();
        fs::remove_dir_all(&workspace).unwrap();
        assert_eq!(
            prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap(),
            workspace
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "reviewed source\n"
        );
    }

    #[test]
    fn sync_moves_an_untouched_workspace_to_the_new_pr_head() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let workspace = prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();
        fs::write(fixture.source.join("new name.rs"), "second push\n").unwrap();
        let second = fixture.push("Push again");

        let synced = sync_from_remote(&workspace.join("nested"), false, Some(remote)).unwrap();
        assert_eq!(
            synced,
            Synced {
                label: "test-org/review-fixture #42".into(),
                from: fixture.pr.head_sha.clone(),
                to: second.head_sha.clone(),
                new_commits: 1,
                conflicted: false,
            }
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "second push\n"
        );
        assert_eq!(drift(&second, &workspace).unwrap(), None);
        assert_eq!(
            pinned(&workspace).unwrap().map(|(_, head)| head),
            Some(second.head_sha.clone())
        );

        let again = sync_from_remote(&workspace, false, Some(remote)).unwrap();
        assert_eq!((again.from, again.new_commits), (second.head_sha, 0));
    }

    #[test]
    fn sync_follows_a_force_push() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let workspace = prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();
        fixture_git(&fixture.source, &["reset", "--hard", &fixture.pr.base_sha]);
        fs::write(fixture.source.join("old(name).rs"), "rewritten history\n").unwrap();
        let rewritten = fixture.push("Rewrite the PR");

        let synced = sync_from_remote(&workspace, false, Some(remote)).unwrap();
        assert_eq!(synced.to, rewritten.head_sha);
        assert_eq!(
            fs::read_to_string(workspace.join("old(name).rs")).unwrap(),
            "rewritten history\n"
        );
        assert!(!workspace.join("new name.rs").exists());
        assert_eq!(drift(&rewritten, &workspace).unwrap(), None);
    }

    #[test]
    fn sync_keeps_local_edits_only_when_asked_to_rebase() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let workspace = prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();
        fs::write(workspace.join("nested/base.rs"), "local review edit\n").unwrap();
        fs::write(fixture.source.join("new name.rs"), "second push\n").unwrap();
        let second = fixture.push("Push again");

        let error = sync_from_remote(&workspace, false, Some(remote)).unwrap_err();
        assert!(error.to_string().contains("local changes"), "{error}");
        assert!(error.to_string().contains("prpr sync --rebase"), "{error}");
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "reviewed source\n"
        );

        let synced = sync_from_remote(&workspace, true, Some(remote)).unwrap();
        assert!(!synced.conflicted);
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "second push\n"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("nested/base.rs")).unwrap(),
            "local review edit\n"
        );
        assert_eq!(working_copy_parent(&workspace).unwrap(), second.head_sha);
    }

    #[test]
    fn sync_reports_conflicts_left_by_a_rebase() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let workspace = prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();
        fs::write(workspace.join("new name.rs"), "local review edit\n").unwrap();
        fs::write(fixture.source.join("new name.rs"), "second push\n").unwrap();
        fixture.push("Push again");

        assert!(
            sync_from_remote(&workspace, true, Some(remote))
                .unwrap()
                .conflicted
        );
    }

    #[test]
    fn sync_carries_commits_stacked_in_the_workspace_only_when_asked_to_rebase() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let workspace = prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();
        fs::write(workspace.join("nested/base.rs"), "stacked commit\n").unwrap();
        run(jj(Some(&workspace)).arg("new")).unwrap();
        fs::write(fixture.source.join("new name.rs"), "second push\n").unwrap();
        fixture.push("Push again");

        let error = sync_from_remote(&workspace, false, Some(remote)).unwrap_err();
        assert!(error.to_string().contains("prpr sync --rebase"), "{error}");

        sync_from_remote(&workspace, true, Some(remote)).unwrap();
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "second push\n"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("nested/base.rs")).unwrap(),
            "stacked commit\n"
        );
    }

    #[test]
    fn sync_is_refused_outside_a_review_workspace() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();
        for directory in [
            fixture.source.clone(),
            fixture.root.join("repos/test-org/review-fixture"),
        ] {
            let error = sync_from_remote(&directory, false, Some(remote)).unwrap_err();
            assert!(
                error.to_string().contains("not a prpr review workspace"),
                "{error}"
            );
        }
    }

    #[test]
    fn checkouts_can_live_outside_the_directory_that_holds_their_repositories() {
        let fixture = Fixture::new();
        let checkouts = fixture.source.parent().unwrap().join("checkouts");
        let locations = Locations {
            root: fixture.root.clone(),
            checkouts: Some(checkouts.clone()),
            repository: None,
        };
        let workspace =
            prepare_from_remote(&fixture.pr, &locations, fixture.source.as_os_str()).unwrap();
        assert_eq!(
            workspace,
            checkouts
                .canonicalize()
                .unwrap()
                .join("review-fixture-pr-42")
        );
        assert!(
            fixture
                .root
                .join("repos/test-org/review-fixture/.jj")
                .exists()
        );
        assert!(!fixture.root.join("workspaces").exists());
    }

    #[test]
    fn checkouts_can_sit_next_to_a_repository() {
        let fixture = Fixture::new();
        let locations = Locations {
            root: fixture.root.clone(),
            checkouts: Some(fixture.source.join("..")),
            repository: None,
        };
        let workspace =
            prepare_from_remote(&fixture.pr, &locations, fixture.source.as_os_str()).unwrap();
        assert_eq!(
            workspace,
            fixture
                .source
                .parent()
                .unwrap()
                .canonicalize()
                .unwrap()
                .join("review-fixture-pr-42")
        );
        assert_eq!(
            fs::read_to_string(fixture.source.join("new name.rs")).unwrap(),
            "reviewed source\n"
        );
    }

    #[test]
    fn a_checkout_name_taken_by_another_repository_is_refused() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let workspace = prepare_from_remote(&fixture.pr, &fixture.locations(), remote).unwrap();

        let namesake = PullRequest {
            id: PrId {
                repo: "other-org/review-fixture".into(),
                number: 42,
            },
            ..fixture.pr.clone()
        };
        for result in [
            prepare_from_remote(&namesake, &fixture.locations(), remote),
            ensure_exists_from_remote(&namesake, &fixture.locations(), remote),
        ] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("test-org/review-fixture #42"), "{error}");
        }
        assert_eq!(drift(&fixture.pr, &workspace).unwrap(), None);

        fs::remove_file(workspace.join(".jj/prpr-pin")).unwrap();
        let error = prepare_from_remote(&fixture.pr, &fixture.locations(), remote)
            .unwrap_err()
            .to_string();
        assert!(error.contains("was not created by prpr"), "{error}");
    }

    fn clone_at_base(fixture: &Fixture, name: &str) -> PathBuf {
        let clone = fixture.source.parent().unwrap().join(name);
        run(Command::new("git")
            .args(["clone", "--quiet"])
            .arg(&fixture.source)
            .arg(&clone))
        .unwrap();
        fixture_git(
            &clone,
            &["switch", "--detach", "--quiet", &fixture.pr.base_sha],
        );
        clone
    }

    /// A Jujutsu repository of the reviewer's own, cloned from the PR's repository, with checkouts placed beside it.
    fn shared(fixture: &Fixture) -> (PathBuf, Locations) {
        let clone = clone_at_base(fixture, "jj-clone");
        // Only the fetch for the review brings the PR's commits into this repository.
        fixture_git(&clone, &["branch", "--quiet", "-D", "main"]);
        fixture_git(&clone, &["remote", "set-head", "origin", "--delete"]);
        fixture_git(&clone, &["update-ref", "-d", "refs/remotes/origin/main"]);
        run(jj(Some(&clone)).args(["git", "init", "--colocate"])).unwrap();
        let locations = Locations {
            root: fixture.root.clone(),
            checkouts: Some(clone.join("..")),
            repository: Some(clone.clone()),
        };
        (clone, locations)
    }

    fn workspace_names(repository: &Path) -> Vec<String> {
        run(jj(Some(repository)).args(["workspace", "list", "-T", "name ++ \"\\n\""]))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_workspace_can_join_the_repository_prpr_was_started_in() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let (clone, locations) = shared(&fixture);
        fs::write(clone.join("work.txt"), "in progress\n").unwrap();
        let remotes = run(jj(Some(&clone)).args(["git", "remote", "list"])).unwrap();

        let workspace = prepare_from_remote(&fixture.pr, &locations, remote).unwrap();
        assert_eq!(
            workspace,
            clone
                .parent()
                .unwrap()
                .canonicalize()
                .unwrap()
                .join("review-fixture-pr-42")
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "reviewed source\n"
        );
        assert_eq!(workspace_names(&clone), ["default", "pr-42"]);
        assert_eq!(
            fs::read_to_string(clone.join("work.txt")).unwrap(),
            "in progress\n"
        );
        assert_eq!(
            fixture_git(&clone, &["rev-parse", "HEAD"]),
            fixture.pr.base_sha
        );
        assert_eq!(fixture_git(&clone, &["branch", "--list", "prpr-*"]), "");
        assert_eq!(
            run(jj(Some(&clone)).args(["git", "remote", "list"])).unwrap(),
            remotes
        );
        assert!(!fixture.root.join("repos").exists());

        fs::write(fixture.source.join("new name.rs"), "second push\n").unwrap();
        let second = fixture.push("Push again");
        assert_eq!(
            prepare_from_remote(&second, &locations, remote).unwrap(),
            workspace
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "second push\n"
        );

        fs::write(fixture.source.join("new name.rs"), "third push\n").unwrap();
        let third = fixture.push("Push once more");
        let synced = sync_from_remote(&workspace, false, Some(remote)).unwrap();
        assert_eq!((synced.from, synced.to), (second.head_sha, third.head_sha));
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "third push\n"
        );
        assert_eq!(fixture_git(&clone, &["branch", "--list", "prpr-*"]), "");
    }

    #[test]
    fn a_force_push_leaves_no_stray_commits_in_the_shared_repository() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let (clone, locations) = shared(&fixture);
        let workspace = prepare_from_remote(&fixture.pr, &locations, remote).unwrap();
        let visible = |sha: &str| {
            !revisions(&clone, &format!("{sha} & ::visible_heads()"))
                .unwrap()
                .is_empty()
        };
        assert!(visible(&fixture.pr.head_sha));

        fixture_git(&fixture.source, &["reset", "--hard", &fixture.pr.base_sha]);
        fs::write(fixture.source.join("old(name).rs"), "rewritten history\n").unwrap();
        let rewritten = fixture.push("Rewrite the PR");
        prepare_from_remote(&rewritten, &locations, remote).unwrap();
        assert_eq!(
            fs::read_to_string(workspace.join("old(name).rs")).unwrap(),
            "rewritten history\n"
        );
        assert!(!visible(&fixture.pr.head_sha));
        assert!(visible(&rewritten.head_sha));
        assert!(visible(&fixture.pr.base_sha));

        run(jj(Some(&clone)).args(["bookmark", "create", "keep", "-r", &rewritten.head_sha]))
            .unwrap();
        fixture_git(&fixture.source, &["reset", "--hard", &fixture.pr.base_sha]);
        fs::write(fixture.source.join("old(name).rs"), "rewritten again\n").unwrap();
        let again = fixture.push("Rewrite the PR again");
        sync_from_remote(&workspace, false, Some(remote)).unwrap();
        assert_eq!(working_copy_parent(&workspace).unwrap(), again.head_sha);
        assert!(visible(&rewritten.head_sha));
    }

    #[test]
    fn an_existing_workspace_stays_in_the_repository_it_was_created_in() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let (clone, locations) = shared(&fixture);
        let isolated = Locations {
            repository: None,
            ..locations.clone()
        };
        let workspace = prepare_from_remote(&fixture.pr, &isolated, remote).unwrap();
        assert_eq!(workspace_names(&clone), ["default"]);

        fs::write(fixture.source.join("new name.rs"), "second push\n").unwrap();
        let second = fixture.push("Push again");
        assert_eq!(
            prepare_from_remote(&second, &locations, remote).unwrap(),
            workspace
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "second push\n"
        );
        assert_eq!(workspace_names(&clone), ["default"]);
    }

    #[test]
    fn a_shared_repository_keeps_its_own_workspace_of_the_same_name() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let (clone, locations) = shared(&fixture);
        let mine = clone.parent().unwrap().join("mine");
        run(jj(Some(&clone))
            .args(["workspace", "add", "--name", "pr-42"])
            .arg(&mine))
        .unwrap();

        let error = prepare_from_remote(&fixture.pr, &locations, remote).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("already has a workspace named pr-42"),
            "{error}"
        );
        assert_eq!(workspace_names(&clone), ["default", "pr-42"]);
        assert!(mine.join(".jj").exists());
    }

    #[test]
    fn a_deleted_shared_workspace_is_created_again() {
        let fixture = Fixture::new();
        let remote = fixture.source.as_os_str();
        let (clone, locations) = shared(&fixture);
        let workspace = prepare_from_remote(&fixture.pr, &locations, remote).unwrap();
        fs::remove_dir_all(&workspace).unwrap();
        assert_eq!(
            prepare_from_remote(&fixture.pr, &locations, remote).unwrap(),
            workspace
        );
        assert_eq!(
            fs::read_to_string(workspace.join("new name.rs")).unwrap(),
            "reviewed source\n"
        );
        assert_eq!(workspace_names(&clone), ["default", "pr-42"]);
    }

    #[test]
    fn checks_out_the_pr_in_a_git_repository_only_when_it_is_clean() {
        let fixture = Fixture::new();
        let clone = clone_at_base(&fixture, "git-clone");
        fs::write(clone.join("old(name).rs"), "uncommitted\n").unwrap();
        let error =
            checkout_here_from_remote(&fixture.pr, &clone, fixture.source.as_os_str()).unwrap_err();
        assert!(error.to_string().contains("Commit or stash"));
        assert_eq!(
            fixture_git(&clone, &["rev-parse", "HEAD"]),
            fixture.pr.base_sha
        );

        fixture_git(&clone, &["checkout", "--", "."]);
        let summary =
            checkout_here_from_remote(&fixture.pr, &clone, fixture.source.as_os_str()).unwrap();
        assert!(summary.contains("detached"));
        assert_eq!(
            fixture_git(&clone, &["rev-parse", "HEAD"]),
            fixture.pr.head_sha
        );
        assert_eq!(
            fs::read_to_string(clone.join("new name.rs")).unwrap(),
            "reviewed source\n"
        );
        assert_eq!(
            fixture_git(
                &clone,
                &["for-each-ref", "--format=%(refname)", "refs/heads"]
            ),
            "refs/heads/main"
        );
    }

    #[test]
    fn checks_out_the_pr_as_a_new_jujutsu_change_and_keeps_existing_work() {
        let fixture = Fixture::new();
        let clone = clone_at_base(&fixture, "jj-clone");
        run(jj(Some(&clone)).args(["git", "init", "--colocate"])).unwrap();
        fs::write(clone.join("work.txt"), "in progress\n").unwrap();
        let summary =
            checkout_here_from_remote(&fixture.pr, &clone, fixture.source.as_os_str()).unwrap();
        assert!(summary.contains("pr-42@prpr"));
        let parent =
            run(jj(Some(&clone)).args(["log", "--no-graph", "-r", "@-", "-T", "commit_id"]))
                .unwrap();
        assert_eq!(parent, fixture.pr.head_sha);
        assert!(!clone.join("work.txt").exists());
        let kept = run(jj(Some(&clone)).args([
            "file",
            "show",
            "-r",
            "description(exact:\"\") & ~@ & mine()",
            "work.txt",
        ]))
        .unwrap();
        assert_eq!(kept, "in progress\n");
        assert_eq!(
            fixture_git(&clone, &["rev-parse", "HEAD"]),
            fixture.pr.head_sha
        );
    }

    #[test]
    fn rejects_a_pr_that_moved_before_checkout() {
        let mut fixture = Fixture::new();
        fixture.pr.head_sha = fixture.pr.base_sha.clone();
        let error = prepare_from_remote(
            &fixture.pr,
            &fixture.locations(),
            fixture.source.as_os_str(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("changed since"));
        assert!(!fixture.root.join("workspaces").exists());
    }

    #[test]
    fn rejects_paths_and_repositories_that_escape_the_cache() {
        assert!(validate_path("../secret").is_err());
        assert!(validate_path("/etc/passwd").is_err());
        assert!(validate_path("safe/../../secret").is_err());
        assert!(validate_path("safe/file.rs").is_ok());
        let mut fixture = Fixture::new();
        fixture.pr.id.repo = "../outside".into();
        assert!(
            prepare_from_remote(
                &fixture.pr,
                &fixture.locations(),
                fixture.source.as_os_str()
            )
            .is_err()
        );
        assert!(!fixture.root.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_files_and_directories() {
        let directory = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/etc/passwd", directory.path().join("link")).unwrap();
        assert!(reject_symlinks(directory.path(), Path::new("link")).is_err());
        std::os::unix::fs::symlink("/etc", directory.path().join("nested")).unwrap();
        assert!(reject_symlinks(directory.path(), Path::new("nested/passwd")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_snapshot_symlinks_before_creating_outside_directories() {
        let fixture = Fixture::new();
        let workspace = prepare_from_remote(
            &fixture.pr,
            &fixture.locations(),
            fixture.source.as_os_str(),
        )
        .unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = ChangedFile {
            filename: "new name.rs".into(),
            previous_filename: Some("nested/base.rs".into()),
            status: "renamed".into(),
            additions: 1,
            deletions: 1,
            patch: None,
        };
        let parent = workspace.join(".jj/prpr-base");
        std::os::unix::fs::symlink(outside.path(), &parent).unwrap();
        assert!(editor_location(&fixture.pr, &file, &Side::Left, 1, &workspace).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        fs::remove_file(&parent).unwrap();

        fs::create_dir(&parent).unwrap();
        let snapshot_root = parent.join(&fixture.pr.base_sha);
        std::os::unix::fs::symlink(outside.path(), &snapshot_root).unwrap();
        assert!(editor_location(&fixture.pr, &file, &Side::Left, 1, &workspace).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        fs::remove_file(&snapshot_root).unwrap();

        fs::create_dir(&snapshot_root).unwrap();
        std::os::unix::fs::symlink(outside.path(), snapshot_root.join("nested")).unwrap();
        assert!(editor_location(&fixture.pr, &file, &Side::Left, 1, &workspace).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_cache_symlinks_before_creating_outside_directories() {
        let fixture = Fixture::new();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(&fixture.root).unwrap();
        let repos = fixture.root.join("repos");
        std::os::unix::fs::symlink(outside.path(), &repos).unwrap();
        assert!(
            prepare_from_remote(
                &fixture.pr,
                &fixture.locations(),
                fixture.source.as_os_str()
            )
            .is_err()
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        fs::remove_file(&repos).unwrap();

        std::os::unix::fs::symlink(outside.path(), fixture.root.join("workspaces")).unwrap();
        assert!(
            prepare_from_remote(
                &fixture.pr,
                &fixture.locations(),
                fixture.source.as_os_str()
            )
            .is_err()
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn times_out_and_terminates_commands_that_keep_their_pipes_open() {
        let started = Instant::now();
        let error = bounded_output(
            Command::new("sh").args(["-c", "sleep 20"]),
            Duration::from_millis(50),
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn drains_large_stdout_and_stderr_without_pipe_deadlock() {
        let result = bounded_output(
            Command::new("sh").args([
                "-c",
                "head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2",
            ]),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout.len(), 262144);
        assert_eq!(result.stderr.len(), 262144);
    }
}
