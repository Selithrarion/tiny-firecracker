use nix::errno::Errno;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, unshare};
use nix::sys::stat::{self, Mode, SFlag};
use nix::unistd::{Gid, Uid, chdir, chown, execv, pivot_root};
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum JailerError {
    #[error("nix error: {0}")]
    Nix(#[from] Errno),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("string conversion error: {0}")]
    StringConversion(#[from] std::ffi::NulError),
    #[error("failed to copy executable to chroot: {source}")]
    CopyExecutable {
        #[source]
        source: std::io::Error,
    },
    #[error("failed to create chroot directory {path}: {source}")]
    CreateChroot {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

pub struct JailerConfig {
    pub id: String,
    pub exec_file: PathBuf,
    pub uid: Uid,
    pub gid: Gid,
    pub chroot_base_dir: PathBuf,
    pub exec_args: Vec<String>,
}

impl JailerConfig {
    pub fn run(self) -> Result<(), JailerError> {
        let chroot_dir = self.chroot_base_dir.join(&self.id);
        fs::create_dir_all(&chroot_dir).map_err(|e| JailerError::CreateChroot {
            path: chroot_dir.clone(),
            source: e,
        })?;

        let exec_file_name = self.copy_exec_to_chroot(&chroot_dir)?;

        setup_chroot(&chroot_dir)?;

        mknod_and_own("/dev/kvm", 10, 232, self.uid, self.gid)?;
        mknod_and_own("/dev/net/tun", 10, 200, self.uid, self.gid)?;
        mknod_and_own("/dev/urandom", 1, 9, self.uid, self.gid)?;
        mknod_and_own("/dev/null", 1, 3, self.uid, self.gid)?;
        mknod_and_own("/dev/ptmx", 5, 2, self.uid, self.gid)?;

        // TODO: set resource limits (cgroups, rlimit)
        // TODO: apply seccomp filters

        nix::unistd::setgid(self.gid)?;
        nix::unistd::setuid(self.uid)?;

        let exec_path_str = exec_file_name.to_string_lossy().into_owned();
        let path = CString::new(exec_path_str)?;
        let mut args: Vec<CString> = self
            .exec_args
            .iter()
            .map(|arg| CString::new(arg.as_str()).map_err(JailerError::from))
            .collect::<Result<_, _>>()?;
        args.insert(0, path.clone());

        execv(&path, &args)?;

        Ok(())
    }

    fn copy_exec_to_chroot(&self, chroot_dir: &Path) -> Result<PathBuf, JailerError> {
        let exec_file_name = self
            .exec_file
            .file_name()
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "exec_file has no name")
            })
            .map_err(|e| JailerError::CopyExecutable { source: e })?;

        let dest_path = chroot_dir.join(exec_file_name);
        fs::copy(&self.exec_file, &dest_path)
            .map_err(|e| JailerError::CopyExecutable { source: e })?;

        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&dest_path, perms)?;

        chown(&dest_path, Some(self.uid), Some(self.gid))?;

        Ok(PathBuf::from(exec_file_name))
    }
}

fn setup_chroot(chroot_dir: &Path) -> Result<(), JailerError> {
    unshare(CloneFlags::CLONE_NEWNS)?;

    mount(
        Some(chroot_dir),
        chroot_dir,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )?;

    chdir(chroot_dir)?;

    let old_root = Path::new(".old_root");
    fs::create_dir(old_root)?;

    pivot_root(Path::new("."), old_root)?;

    umount2(old_root, MntFlags::MNT_DETACH)?;
    fs::remove_dir(old_root)?;

    Ok(())
}

fn mknod_and_own(
    path: &str,
    major: u64,
    minor: u64,
    uid: Uid,
    gid: Gid,
) -> Result<(), JailerError> {
    let path_obj = Path::new(path);
    if let Some(parent) = path_obj.parent() {
        fs::create_dir_all(parent)?;
    }

    let dev = stat::makedev(major, minor);
    stat::mknod(
        path_obj,
        SFlag::S_IFCHR,
        Mode::from_bits(0o660).unwrap(),
        dev,
    )?;
    chown(path_obj, Some(uid), Some(gid))?;

    Ok(())
}
