pub fn split_repo(repo: &str) -> Option<(&str, &str)> {
    let (owner, name) = repo.split_once('/')?;
    if valid_repo_part(owner) && valid_repo_part(name) {
        Some((owner, name))
    } else {
        None
    }
}

pub fn valid_repo(repo: &str) -> bool {
    split_repo(repo).is_some()
}

fn valid_repo_part(part: &str) -> bool {
    if part.is_empty() || part == "." || part == ".." {
        return false;
    }
    part.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
