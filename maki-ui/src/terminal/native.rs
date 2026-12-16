#[cfg(unix)]
mod platform {
    use std::io::{self, stdout};

    use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};

    pub(in super::super) struct Console {
        mode: Termios,
    }

    impl Console {
        pub(in super::super) fn capture() -> io::Result<Self> {
            Ok(Self {
                mode: tcgetattr(stdout())?,
            })
        }

        pub(in super::super) fn restore(&self) {
            let _ = tcsetattr(stdout(), OptionalActions::Flush, &self.mode);
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::fs::{File, OpenOptions};
    use std::io::{self, stdout};
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{
        FlushConsoleInputBuffer, GetConsoleMode, SetConsoleMode,
    };

    const CONSOLE_INPUT: &str = "CONIN$";

    pub(in super::super) struct Console {
        input: File,
        input_mode: u32,
        output_mode: u32,
    }

    fn console_mode(handle: HANDLE) -> io::Result<u32> {
        let mut mode = 0;
        // Safety: handle is a live console handle and mode is a valid output pointer.
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(mode)
    }

    impl Console {
        pub(in super::super) fn capture() -> io::Result<Self> {
            let input = OpenOptions::new()
                .read(true)
                .write(true)
                .open(CONSOLE_INPUT)?;
            let input_mode = console_mode(input.as_raw_handle())?;
            let output_mode = console_mode(stdout().as_raw_handle())?;
            Ok(Self {
                input,
                input_mode,
                output_mode,
            })
        }

        pub(in super::super) fn restore(&self) {
            // Safety: input and stdout remain live handles for the duration of these calls.
            unsafe {
                FlushConsoleInputBuffer(self.input.as_raw_handle());
                SetConsoleMode(self.input.as_raw_handle(), self.input_mode);
                SetConsoleMode(stdout().as_raw_handle(), self.output_mode);
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use std::io;

    pub(in super::super) struct Console;

    impl Console {
        pub(in super::super) fn capture() -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "terminal mode capture is unsupported on this platform",
            ))
        }

        pub(in super::super) fn restore(&self) {}
    }
}

pub(super) use platform::Console;
