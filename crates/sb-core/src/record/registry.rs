//! The repositories the hubs claim, and the checkout a directory lies in.
//!
//! An `active` or `planned` hub claims every absolute path under `repositories[].local`. The
//! claimed path is a registered repository when it is the root of a Git work tree here (it
//! holds `.git`). A checkout is such a root or a linked work tree of it: both name one Git
//! common directory, which is how a work tree is matched to its repository, from files alone
//! (`.git`, `gitdir:` and `commondir`), without a Git call. The Vault itself is never a
//! registered repository: a commit that acknowledges it would move its `HEAD`.

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::Serialize;

use super::trailer::trimmed;
use crate::documents::yaml::Value;
use crate::documents::{Document, lint};
use crate::view::fs_git_dirs;

/// A repository an `active` or `planned` hub lists.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Claim {
    /// The owner: the hub's folder.
    pub owner: String,
    /// The repository as the hub lists it, without a trailing `/`.
    pub repository: String,
}

/// The checkout a directory lies in and the claim it falls under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub claim: Claim,
    /// The root of the work tree: the claimed path or a linked work tree of it.
    pub checkout: PathBuf,
}

/// Whether a hub status claims repositories.
pub fn claiming(status: Option<&str>) -> bool {
    matches!(status, Some("active" | "planned"))
}

fn claim(owner: &str, local: &str) -> Option<Claim> {
    let repository = trimmed(local);
    (repository.starts_with('/')).then(|| Claim {
        owner: owner.to_owned(),
        repository: repository.to_owned(),
    })
}

/// The claims of one hub as a write leaves it.
pub fn claims_of_hub(hub: &Document) -> Vec<Claim> {
    let Some(owner) = hub.place.owner_root.as_deref() else {
        return Vec::new();
    };
    if !claiming(hub.field("status").and_then(Value::as_str)) {
        return Vec::new();
    }
    lint::repositories(hub)
        .iter()
        .filter_map(|local| claim(owner, local))
        .collect()
}

/// Every claim the index holds, by owner.
pub fn claims_of_index(search: &Connection) -> rusqlite::Result<Vec<Claim>> {
    let mut stmt = search
        .prepare("SELECT scope, frontmatter_json FROM notes WHERE role = 'hub' ORDER BY scope")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut found = Vec::new();
    for row in rows {
        let (owner, fm) = row?;
        let fm: serde_json::Value = serde_json::from_str(&fm).unwrap_or_default();
        if !claiming(fm["status"].as_str()) {
            continue;
        }
        for repo in fm["repositories"].as_array().into_iter().flatten() {
            if let Some(found_claim) = repo["local"].as_str().and_then(|l| claim(&owner, l)) {
                found.push(found_claim);
            }
        }
    }
    Ok(found)
}

/// The Git root of `dir`: the nearest ancestor (or `dir` itself) holding `.git`, found from
/// the filesystem alone.
pub fn git_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|d| std::fs::symlink_metadata(d.join(".git")).is_ok())
        .map(Path::to_owned)
}

/// The Git common directory of the work tree rooted at `root`, as the filesystem resolves it.
pub fn common_dir(root: &Path) -> Option<PathBuf> {
    let (_, common) = fs_git_dirs(root)?;
    std::fs::canonicalize(common).ok()
}

/// Whether two listed paths name one repository: the same text, or the same directory.
pub fn same_repository(a: &str, b: &str) -> bool {
    let (a, b) = (trimmed(a), trimmed(b));
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

/// The claims that are registered repositories on this machine: the listed path is the root
/// of a Git work tree other than the Vault.
pub fn registered(claims: &[Claim], vault: &Path) -> Vec<Claim> {
    let vault_common = common_dir(vault);
    claims
        .iter()
        .filter(|c| {
            common_dir(Path::new(&c.repository))
                .is_some_and(|common| Some(&common) != vault_common.as_ref())
        })
        .cloned()
        .collect()
}

/// The checkout `dir` lies in, when it belongs to a registered repository: its Git root is a
/// claimed path, or a linked work tree of one. A hub may list a linked work tree beside its
/// repository: the claim that lists the checkout's own root wins over one that lists another
/// work tree of the repository. Among equals, the first owner wins.
pub fn locate(claims: &[Claim], dir: &Path, vault: &Path) -> Option<Located> {
    let checkout = git_root(dir)?;
    let common = common_dir(&checkout)?;
    if Some(&common) == common_dir(vault).as_ref() {
        return None;
    }
    let root = std::fs::canonicalize(&checkout).ok();
    let of_repository: Vec<&Claim> = claims
        .iter()
        .filter(|c| common_dir(Path::new(&c.repository)).as_ref() == Some(&common))
        .collect();
    of_repository
        .iter()
        .find(|c| root.is_some() && std::fs::canonicalize(&c.repository).ok() == root)
        .or(of_repository.first())
        .map(|c| Located {
            claim: (*c).clone(),
            checkout,
        })
}

/// The linked work tree of `repository` that `dir` lies in, when it is one and is not the
/// repository's own root.
pub fn linked_checkout(repository: &Path, dir: &Path) -> Option<PathBuf> {
    let checkout = git_root(dir)?;
    let same = common_dir(&checkout)? == common_dir(repository)?;
    let own = std::fs::canonicalize(&checkout).ok()? == std::fs::canonicalize(repository).ok()?;
    (same && !own).then_some(checkout)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::documents::{Reading, parse};

    fn hub(path: &str, text: &str) -> Document {
        match parse(path, text.as_bytes()).unwrap() {
            Reading::Document(d) => d,
            Reading::Rejected(r) => panic!("{:?}", r.problems),
        }
    }

    #[test]
    fn only_active_and_planned_hubs_claim_absolute_paths() {
        let text = |status: &str| {
            format!(
                "---\nstatus: {status}\nrepositories:\n  - local: /srv/src/app/\n  - local: \
                 '/srv/my projects/api'\n  - local: relative/path\n---\n# App\n\nThe hub.\n"
            )
        };
        let claims = claims_of_hub(&hub("Projects/app/app.md", &text("active")));
        assert_eq!(
            claims,
            [
                Claim {
                    owner: "Projects/app".into(),
                    repository: "/srv/src/app".into()
                },
                Claim {
                    owner: "Projects/app".into(),
                    repository: "/srv/my projects/api".into()
                },
            ]
        );
        assert_eq!(
            claims_of_hub(&hub("Projects/app/app.md", &text("planned"))).len(),
            2
        );
        for ended in ["completed", "cancelled"] {
            assert!(claims_of_hub(&hub("Projects/app/app.md", &text(ended))).is_empty());
        }
        // A document that is no hub claims nothing.
        assert!(claims_of_hub(&hub("Projects/app/notes.md", "# N\n\nA note.\n")).is_empty());
        assert!(claiming(Some("active")) && !claiming(None) && !claiming(Some("done")));
    }

    /// A work tree made of files alone: `.git` as a directory, and a linked one whose `.git`
    /// file names a directory that points back with `commondir`.
    #[test]
    fn a_linked_work_tree_is_its_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let main = root.join("app");
        fs::create_dir_all(main.join(".git/worktrees/side")).unwrap();
        fs::create_dir_all(main.join("src/deep")).unwrap();
        fs::write(main.join(".git/worktrees/side/commondir"), "../..\n").unwrap();
        let side = root.join("side tree");
        fs::create_dir_all(side.join("src")).unwrap();
        fs::write(
            side.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/side").display()),
        )
        .unwrap();
        let other = root.join("other");
        fs::create_dir_all(other.join(".git")).unwrap();
        let vault = root.join("vault");
        fs::create_dir_all(vault.join(".git")).unwrap();
        let plain = root.join("plain");
        fs::create_dir_all(&plain).unwrap();

        let claims = vec![
            Claim {
                owner: "Projects/app".into(),
                repository: main.display().to_string(),
            },
            Claim {
                owner: "Projects/vault".into(),
                repository: vault.display().to_string(),
            },
            Claim {
                owner: "Projects/gone".into(),
                repository: root.join("missing").display().to_string(),
            },
            Claim {
                owner: "Projects/plain".into(),
                repository: plain.display().to_string(),
            },
        ];
        for (dir, checkout) in [
            (main.clone(), &main),
            (main.join("src/deep"), &main),
            (side.clone(), &side),
            (side.join("src"), &side),
        ] {
            let found = locate(&claims, &dir, &vault).unwrap();
            assert_eq!(found.claim.owner, "Projects/app", "{}", dir.display());
            assert_eq!(&found.checkout, checkout, "{}", dir.display());
        }
        // Another repository, a plain directory, and the Vault although a hub lists it.
        assert_eq!(locate(&claims, &other, &vault), None);
        assert_eq!(locate(&claims, &plain, &vault), None);
        assert_eq!(locate(&claims, &vault, &vault), None);
        assert_eq!(registered(&claims, &vault), claims[..1]);

        // A hub that also lists the linked work tree by its own path: each checkout falls
        // under the claim that lists its own root, whichever stands first.
        let side_claim = Claim {
            owner: "Projects/app".into(),
            repository: side.display().to_string(),
        };
        for both in [
            vec![claims[0].clone(), side_claim.clone()],
            vec![side_claim.clone(), claims[0].clone()],
        ] {
            for (dir, listed) in [(main.join("src/deep"), &main), (side.join("src"), &side)] {
                let found = locate(&both, &dir, &vault).unwrap();
                assert_eq!(found.claim.repository, listed.display().to_string());
                assert_eq!(&found.checkout, listed);
            }
            assert_eq!(registered(&both, &vault).len(), 2);
        }

        assert_eq!(
            linked_checkout(&main, &side.join("src")),
            Some(side.clone())
        );
        assert_eq!(linked_checkout(&main, &main.join("src")), None);
        assert_eq!(linked_checkout(&main, &other), None);

        // A repository listed through a symlink is the same repository.
        let link = root.join("link");
        std::os::unix::fs::symlink(&main, &link).unwrap();
        assert!(same_repository(
            &link.display().to_string(),
            &format!("{}/", main.display())
        ));
        assert!(!same_repository(
            &main.display().to_string(),
            &other.display().to_string()
        ));
    }
}
