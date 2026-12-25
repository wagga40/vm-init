#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

use vm_init::config::accounts::TargetAccount;
use vm_init::reconcile::{CmdExec, CmdOutput, ReconcileError};
use vm_init::runtime::{CommandRunner, RuntimeError};

#[derive(Debug, Clone)]
pub struct RecordedCall {
    pub kind: String,
    pub program: String,
    pub args: Vec<String>,
}

type DownloadHandler = Box<dyn Fn(&str, &Path) -> Result<(), ReconcileError>>;

pub struct MockSystem {
    pub installed: Vec<String>,
    pub arch: String,
    pub calls: RefCell<Vec<RecordedCall>>,
    pub written_files: RefCell<BTreeMap<String, Vec<u8>>>,
    capture_responses: RefCell<VecDeque<Result<CmdOutput, RuntimeError>>>,
    status_responses: RefCell<VecDeque<i32>>,
    apt_responses: RefCell<VecDeque<Result<CmdOutput, RuntimeError>>>,
    download_handler: RefCell<Option<DownloadHandler>>,
}

impl Default for MockSystem {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl MockSystem {
    pub fn new(installed: &[&str]) -> Self {
        Self {
            installed: installed.iter().map(|s| (*s).to_string()).collect(),
            arch: "amd64".to_string(),
            calls: RefCell::new(Vec::new()),
            written_files: RefCell::new(BTreeMap::new()),
            capture_responses: RefCell::new(VecDeque::new()),
            status_responses: RefCell::new(VecDeque::new()),
            apt_responses: RefCell::new(VecDeque::new()),
            download_handler: RefCell::new(None),
        }
    }

    pub fn with_arch(mut self, arch: &str) -> Self {
        self.arch = arch.to_string();
        self
    }

    pub fn push_capture(&self, status: i32, stdout: &str, stderr: &str) {
        self.capture_responses.borrow_mut().push_back(Ok(CmdOutput {
            status,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        }));
    }

    pub fn push_capture_err(&self, err: RuntimeError) {
        self.capture_responses.borrow_mut().push_back(Err(err));
    }

    pub fn push_status(&self, status: i32) {
        self.status_responses.borrow_mut().push_back(status);
    }

    pub fn push_apt(&self, status: i32, stdout: &str, stderr: &str) {
        self.apt_responses.borrow_mut().push_back(Ok(CmdOutput {
            status,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        }));
    }

    pub fn push_apt_err(&self, err: RuntimeError) {
        self.apt_responses.borrow_mut().push_back(Err(err));
    }

    pub fn set_download_handler(
        &self,
        handler: impl Fn(&str, &Path) -> Result<(), ReconcileError> + 'static,
    ) {
        *self.download_handler.borrow_mut() = Some(Box::new(handler));
    }

    pub fn recorded_calls(&self) -> Vec<RecordedCall> {
        self.calls.borrow().clone()
    }

    fn record(&self, kind: &str, program: &str, args: &[&str]) {
        self.calls.borrow_mut().push(RecordedCall {
            kind: kind.to_string(),
            program: program.to_string(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
        });
    }

    fn pop_capture(&self) -> Result<CmdOutput, RuntimeError> {
        self.capture_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(CmdOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            }))
    }
}

impl CmdExec for MockSystem {
    fn run_capture(&self, program: &str, args: &[&str]) -> Result<CmdOutput, ReconcileError> {
        self.probe(program, args).map_err(Into::into)
    }

    fn run_status(&self, program: &str, args: &[&str]) -> Result<i32, ReconcileError> {
        self.record("status", program, args);
        Ok(self.status_responses.borrow_mut().pop_front().unwrap_or(0))
    }

    fn is_installed(&self, program: &str) -> bool {
        self.installed.iter().any(|p| p == program)
    }

    fn download_file(&self, url: &str, dest: &Path) -> Result<(), ReconcileError> {
        self.record("download", url, &[&dest.to_string_lossy()]);
        if let Some(ref handler) = *self.download_handler.borrow() {
            handler(url, dest)
        } else {
            Err(ReconcileError::CommandFailed {
                command: format!("download {url}"),
                message: "download hook is not configured".to_string(),
            })
        }
    }
}

impl CommandRunner for MockSystem {
    fn run(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.record("run", program, args);
        self.pop_capture()
    }

    fn run_quiet(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.record("run_quiet", program, args);
        self.pop_capture()
    }

    fn probe(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.record("probe", program, args);
        self.pop_capture()
    }

    fn run_apt(&self, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.record("run_apt", "apt-get", args);
        self.apt_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or(Ok(CmdOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            }))
    }

    fn write_user_file(
        &self,
        account: &TargetAccount,
        dest: &Path,
        content: &[u8],
    ) -> Result<(), RuntimeError> {
        self.record("write_user_file", &account.name, &[&dest.to_string_lossy()]);
        self.written_files
            .borrow_mut()
            .insert(dest.to_string_lossy().into_owned(), content.to_vec());
        Ok(())
    }

    fn run_as_user(
        &self,
        account: &TargetAccount,
        program: &str,
        args: &[&str],
    ) -> Result<CmdOutput, RuntimeError> {
        self.record(&format!("run_as_user:{}", account.name), program, args);
        self.pop_capture()
    }

    fn dpkg_arch(&self) -> Result<String, RuntimeError> {
        Ok(self.arch.clone())
    }

    fn as_cmd_exec(&self) -> &dyn CmdExec {
        self
    }
}
