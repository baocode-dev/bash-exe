//! `mkfifo` on Windows, whose FIFOs are this program's own (`pi_vfs::fifo`).

use std::ffi::OsString;

use clap::Parser;
use uucore::display::Quotable;

use crate::host::{Host, Utility, strip_errno};

/// Create named pipes (FIFOs) with the given NAMEs.
#[derive(Parser)]
#[command(name = "mkfifo", version)]
pub(crate) struct Mkfifo {
	/// Accepted and ignored: Windows files have no permission bits.
	#[arg(short, long, value_name = "MODE")]
	mode: Option<String>,

	#[arg(value_name = "NAME", required = true)]
	names: Vec<OsString>,
}

impl Utility for Mkfifo {
	const NAME: &'static str = "mkfifo";

	fn run(self, host: &mut Host) -> i32 {
		for name in &self.names {
			if let Err(error) = host.fs().make_fifo(host.resolve(name), 0o666) {
				let error = strip_errno(&error);
				host.error(format_args!("cannot create fifo {}: {error}", name.quote()), 1);
			}
		}
		host.exit_code()
	}
}
