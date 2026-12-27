//! Data directory layout. Everything lives in `<dir-of-binary>/data` (F5),
//! cwd-independent. `MYMKVM_DATA_DIR` overrides for tests/dev.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Paths {
    /// Directory containing the binary (data root anchor).
    pub bin_dir: PathBuf,
    /// `./data` next to the binary.
    pub data: PathBuf,
}

impl Paths {
    pub fn discover() -> Paths {
        if let Ok(d) = std::env::var("MYMKVM_DATA_DIR") {
            let data = PathBuf::from(d);
            let bin_dir = data.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
            return Paths { bin_dir, data };
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mymkvm"));
        // canonicalize so a symlinked binary anchors data next to the real file
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        let bin_dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
        let data = bin_dir.join("data");
        Paths { bin_dir, data }
    }

    pub fn from_data(data: impl Into<PathBuf>) -> Paths {
        let data = absolutize(data.into());
        let bin_dir = data.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
        Paths { bin_dir, data }
    }

    pub fn recipe(&self) -> PathBuf {
        self.data.join("recipe.toml")
    }
    pub fn cache(&self) -> PathBuf {
        self.data.join("cache")
    }
    pub fn qemu_dir(&self) -> PathBuf {
        self.data.join("qemu")
    }
    pub fn qemu_src(&self) -> PathBuf {
        self.qemu_dir().join("src")
    }
    pub fn qemu_build(&self) -> PathBuf {
        self.qemu_dir().join("build")
    }
    pub fn qemu_inst(&self) -> PathBuf {
        self.qemu_dir().join("inst")
    }
    pub fn pool(&self) -> PathBuf {
        self.data.join("pool")
    }
    pub fn images(&self) -> PathBuf {
        self.data.join("images")
    }
    pub fn firmware(&self) -> PathBuf {
        self.data.join("firmware")
    }
    pub fn run(&self) -> PathBuf {
        self.data.join("run")
    }
    pub fn logs(&self) -> PathBuf {
        self.data.join("logs")
    }
    pub fn state(&self) -> PathBuf {
        self.data.join("state")
    }

    pub fn create_all(&self) -> std::io::Result<()> {
        for d in [
            self.data.clone(),
            self.cache(),
            self.qemu_dir(),
            self.pool(),
            self.images(),
            self.firmware(),
            self.run(),
            self.logs(),
            self.state(),
        ] {
            std::fs::create_dir_all(&d)?;
        }
        Ok(())
    }
}

pub fn parent_dir(p: &Path) -> PathBuf {
    p.parent().map(|x| x.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
}

/// Make a path absolute and normalized (canonicalize the deepest existing ancestor).
pub fn absolutize(p: PathBuf) -> PathBuf {
    let joined = if p.is_absolute() {
        p
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(p),
            Err(_) => p,
        }
    };
    if let Ok(c) = std::fs::canonicalize(&joined) {
        return c;
    }
    // walk up to the nearest existing ancestor, canonicalize it, re-append the tail
    let mut tail = Vec::new();
    let mut cur = joined.clone();
    loop {
        match cur.parent() {
            Some(par) if cur.file_name().is_some() => {
                if let Some(name) = cur.file_name() {
                    tail.push(name.to_os_string());
                }
                let par = par.to_path_buf();
                if par.exists() {
                    let mut base = std::fs::canonicalize(&par).unwrap_or(par);
                    for t in tail.iter().rev() {
                        base.push(t);
                    }
                    return base;
                }
                cur = par;
            }
            _ => return joined,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_data_is_absolute() {
        let p = Paths::from_data("rel/data");
        assert!(p.data.is_absolute(), "data dir must be absolute: {}", p.data.display());
        assert!(p.bin_dir.is_absolute());
    }
}
