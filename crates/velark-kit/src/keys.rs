//! Keys as text, and a key that outlives the program.
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};
use velark_native::{Identity, PublicKey};

/// 64 hex digits, to hand a key to somebody.
pub fn key_to_text(key: &PublicKey) -> String {
    key.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reads what `key_to_text` wrote, also in capitals.
pub fn key_from_text(text: &str) -> Option<PublicKey> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut key = [0; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(key)
}

/// The identity whose private key is in this file. Makes one and stores it there if there is
/// no such file, and never writes over one. It blocks.
///
/// Whoever has the file can pose as its owner. On Unix only the user can read a new one,
/// elsewhere it has the permissions of its folder.
pub fn stored_identity(path: &Path) -> io::Result<Identity> {
    match read_identity(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => new_identity(path),
        result => result,
    }
}

fn read_identity(path: &Path) -> io::Result<Identity> {
    let mut bytes = Vec::new();
    // One more than a key, to tell a longer file from a key.
    File::open(path)?.take(33).read_to_end(&mut bytes)?;
    let private = <[u8; 32]>::try_from(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "a key file has 32 bytes"))?;
    Ok(Identity::from_private(private))
}

/// The key is written elsewhere first and then given its name in one step. So a crash leaves
/// no half a key there, and of programs that start together all get the same.
fn new_identity(path: &Path) -> io::Result<Identity> {
    let identity = Identity::generate().map_err(|e| io::Error::other(e.to_string()))?;
    // Its public key makes the name unlike any other.
    let mark = &key_to_text(&identity.public())[..16];
    let mut draft = path.as_os_str().to_owned();
    draft.push(format!(".{mark}.key"));
    let draft = Path::new(&draft);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let store = |to: &Path| {
        let mut file = options.open(to)?;
        file.write_all(identity.private())?;
        file.sync_all()
    };
    // Unlike a renaming, a link is refused if there is a file already.
    let named = store(draft).map(|()| std::fs::hard_link(draft, path));
    let _ = std::fs::remove_file(draft);
    match named? {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return read_identity(path),
        // Simple file systems, as on memory cards, know no links, and every system says so
        // in another way.
        Err(_) => store(path)?,
        Ok(()) => {}
    }
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_brings_a_key_back() {
        let key: PublicKey = std::array::from_fn(|i| i as u8 * 8);
        let text = key_to_text(&key);
        assert_eq!(key_from_text(&text), Some(key));
        assert_eq!(key_from_text(&text.to_uppercase()), Some(key));
        // The last two have 64 bytes, but not 64 digits.
        for bad in ["", &text[1..], &"+1".repeat(32), &"é".repeat(32)] {
            assert_eq!(key_from_text(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_stored_key_stays_and_other_files_are_left_alone() {
        let name = format!("velark-key-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let first = stored_identity(&path).unwrap().public();
        assert_eq!(stored_identity(&path).unwrap().public(), first);
        std::fs::write(&path, b"somebody's notes").unwrap();
        let refused = stored_identity(&path).err().map(|e| e.kind());
        let content = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(refused, Some(io::ErrorKind::InvalidData));
        assert_eq!(content, b"somebody's notes");
    }

    #[test]
    fn programs_that_start_together_agree_on_a_key() {
        let folder = std::env::temp_dir().join(format!("velark-keys-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("room.key");
        let all: Vec<_> = (0..16)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || stored_identity(&path).map(|i| i.public()))
            })
            .collect();
        let keys: Vec<_> = all.into_iter().map(|t| t.join().unwrap()).collect();
        let left = std::fs::read_dir(&folder).unwrap().count();
        std::fs::remove_dir_all(&folder).unwrap();
        let first = keys[0].as_ref().unwrap();
        assert!(keys.iter().all(|k| k.as_ref().is_ok_and(|k| k == first)));
        assert_eq!(left, 1, "something else was left behind");
    }
}
