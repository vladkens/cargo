use std::{fs::File, io::Error};

/// Reset stdin and stdout to the attached console / tty for the duration of the closure.
/// If no console is available, stdin and stdout will be redirected to null.
pub fn stdin_stdout_to_console<F, T>(f: F) -> Result<T, Error>
where
    F: FnOnce() -> T,
{
    let open_read = |f| std::fs::OpenOptions::new().read(true).write(true).open(f);
    let open_write = |f| std::fs::OpenOptions::new().write(true).open(f);

    // Writable, as changing the console mode for `read_hidden_line` needs write access
    let mut stdin = open_read(imp::IN_DEVICE).or_else(|_| File::open(imp::NULL_DEVICE))?;
    let mut stdout = open_write(imp::OUT_DEVICE).or_else(|_| open_write(imp::NULL_DEVICE))?;

    let _stdin_guard = imp::ReplacementGuard::new(Stdio::Stdin, &mut stdin)?;
    let _stdout_guard = imp::ReplacementGuard::new(Stdio::Stdout, &mut stdout)?;
    Ok(f())
}

/// Read a line from the terminal on stdin without echoing it.
pub fn read_hidden_line() -> Result<String, Error> {
    let line = imp::read_hidden_line();
    // The newline is not echoed either
    eprintln!();
    Ok(line?.trim().to_string())
}

enum Stdio {
    Stdin,
    Stdout,
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::{fs::File, io::Error, os::windows::prelude::AsRawHandle};

    use windows_sys::Win32::{
        Foundation::{FALSE, HANDLE, INVALID_HANDLE_VALUE, TRUE},
        System::Console::{
            ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_HANDLE, STD_INPUT_HANDLE,
            STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode, SetStdHandle,
        },
    };
    use windows_sys::core::BOOL;

    use super::Stdio;
    pub const OUT_DEVICE: &str = "CONOUT$";
    pub const IN_DEVICE: &str = "CONIN$";
    pub const NULL_DEVICE: &str = "NUL";

    /// Restores previous stdio when dropped.
    pub struct ReplacementGuard {
        std_handle: STD_HANDLE,
        previous: HANDLE,
    }

    impl ReplacementGuard {
        pub(super) fn new(stdio: Stdio, replacement: &mut File) -> Result<ReplacementGuard, Error> {
            let std_handle = match stdio {
                Stdio::Stdin => STD_INPUT_HANDLE,
                Stdio::Stdout => STD_OUTPUT_HANDLE,
            };

            let previous;
            unsafe {
                // Make a copy of the current handle
                previous = GetStdHandle(std_handle);
                if previous == INVALID_HANDLE_VALUE {
                    return Err(std::io::Error::last_os_error());
                }

                // Replace stdin with the replacement handle
                if SetStdHandle(std_handle, replacement.as_raw_handle() as HANDLE) == 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }

            Ok(ReplacementGuard {
                std_handle,
                previous,
            })
        }
    }

    impl Drop for ReplacementGuard {
        fn drop(&mut self) {
            unsafe {
                // Put previous handle back in to stdin
                SetStdHandle(self.std_handle, self.previous);
            }
        }
    }

    static INPUT_MODE: AtomicU32 = AtomicU32::new(0);

    /// Restores the console mode before ^C ends the process.
    unsafe extern "system" fn restore_input_mode(_ctrl_type: u32) -> BOOL {
        unsafe {
            SetConsoleMode(
                GetStdHandle(STD_INPUT_HANDLE),
                INPUT_MODE.load(Ordering::Relaxed),
            );
        }
        FALSE
    }

    pub fn read_hidden_line() -> Result<String, Error> {
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut mode = 0;
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return Err(Error::last_os_error());
        }
        INPUT_MODE.store(mode, Ordering::Relaxed);
        if unsafe { SetConsoleCtrlHandler(Some(restore_input_mode), TRUE) } == 0 {
            return Err(Error::last_os_error());
        }

        let line = if unsafe { SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) } == 0 {
            Err(Error::last_os_error())
        } else {
            let mut line = String::new();
            let read = std::io::stdin().read_line(&mut line).map(|_| line);
            unsafe { SetConsoleMode(handle, mode) };
            read
        };

        unsafe { SetConsoleCtrlHandler(Some(restore_input_mode), FALSE) };
        line
    }
}

#[cfg(unix)]
mod imp {
    use std::io::{BufRead, Error, ErrorKind};
    use std::{fs::File, mem::MaybeUninit, os::fd::AsRawFd};

    use libc::{
        ECHO, ECHONL, ICANON, ISIG, SIGINT, STDIN_FILENO, STDOUT_FILENO, TCSANOW, VEOF, VERASE,
        VINTR, VKILL, VMIN, VTIME, close, dup, dup2, raise, tcgetattr, tcsetattr, termios,
    };

    use super::Stdio;
    pub const IN_DEVICE: &str = "/dev/tty";
    pub const OUT_DEVICE: &str = "/dev/tty";
    pub const NULL_DEVICE: &str = "/dev/null";

    /// Restores previous stdio when dropped.
    pub struct ReplacementGuard {
        std_fileno: i32,
        previous: i32,
    }

    impl ReplacementGuard {
        pub(super) fn new(stdio: Stdio, replacement: &mut File) -> Result<ReplacementGuard, Error> {
            let std_fileno = match stdio {
                Stdio::Stdin => STDIN_FILENO,
                Stdio::Stdout => STDOUT_FILENO,
            };

            let previous;
            unsafe {
                // Duplicate the existing stdin file to a new descriptor
                previous = dup(std_fileno);
                if previous == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // Replace stdin with the replacement file
                if dup2(replacement.as_raw_fd(), std_fileno) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }

            Ok(ReplacementGuard {
                std_fileno,
                previous,
            })
        }
    }

    impl Drop for ReplacementGuard {
        fn drop(&mut self) {
            unsafe {
                // Put previous file back in to stdin
                dup2(self.previous, self.std_fileno);
                // Close the file descriptor we used as a backup
                close(self.previous);
            }
        }
    }

    pub fn read_hidden_line() -> Result<String, Error> {
        let mut term = MaybeUninit::<termios>::uninit();
        if unsafe { tcgetattr(STDIN_FILENO, term.as_mut_ptr()) } == -1 {
            return Err(Error::last_os_error());
        }
        let original = unsafe { term.assume_init() };

        // Read byte by byte with signals off, so the terminal is restored before ^C
        let mut hidden = original;
        hidden.c_lflag &= !(ECHO | ECHONL | ICANON | ISIG);
        hidden.c_cc[VMIN] = 1;
        hidden.c_cc[VTIME] = 0;
        if unsafe { tcsetattr(STDIN_FILENO, TCSANOW, &hidden) } == -1 {
            return Err(Error::last_os_error());
        }

        let keys = Keys {
            erase: original.c_cc[VERASE],
            kill: original.c_cc[VKILL],
            interrupt: original.c_cc[VINTR],
            eof: original.c_cc[VEOF],
        };
        let line = read_line_with_keys(std::io::stdin().lock(), &keys);

        unsafe {
            tcsetattr(STDIN_FILENO, TCSANOW, &original);
            if line
                .as_ref()
                .is_err_and(|e| e.kind() == ErrorKind::Interrupted)
            {
                raise(SIGINT);
            }
        }
        line
    }

    /// Line editing keys of the terminal.
    pub(super) struct Keys {
        pub erase: u8,
        pub kill: u8,
        pub interrupt: u8,
        pub eof: u8,
    }

    /// Read a line, applying the line editing keys as the terminal does.
    pub(super) fn read_line_with_keys(input: impl BufRead, keys: &Keys) -> Result<String, Error> {
        let mut line = Vec::new();
        for byte in input.bytes() {
            match byte? {
                b'\n' | b'\r' => break,
                b if b == keys.eof => break,
                b if b == keys.interrupt => return Err(ErrorKind::Interrupted.into()),
                b if b == keys.erase => {
                    // Remove the last character with its UTF-8 continuation bytes
                    while let Some(b) = line.pop() {
                        if b & 0xC0 != 0x80 {
                            break;
                        }
                    }
                }
                b if b == keys.kill => line.clear(),
                // Like ^Z and ^\, which are not signals with `ISIG` off
                b if b.is_ascii_control() => {}
                b => line.push(b),
            }
        }
        String::from_utf8(line).map_err(|e| Error::new(ErrorKind::InvalidData, e))
    }
}

#[cfg(test)]
mod test {
    use std::fs::OpenOptions;
    use std::io::{Seek, Write};

    use super::Stdio;
    use super::imp::ReplacementGuard;

    #[test]
    fn stdin() {
        let tempdir = snapbox::dir::DirRoot::mutable_temp().unwrap();
        let file = tempdir.path().unwrap().join("stdin");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(file)
            .unwrap();

        writeln!(&mut file, "hello").unwrap();
        file.seek(std::io::SeekFrom::Start(0)).unwrap();
        {
            let _guard = ReplacementGuard::new(Stdio::Stdin, &mut file).unwrap();
            let line = std::io::stdin().lines().next().unwrap().unwrap();
            assert_eq!(line, "hello");
        }
    }

    #[cfg(unix)]
    #[test]
    fn hidden_line_editing() {
        use super::imp::{Keys, read_line_with_keys};

        let keys = Keys {
            erase: 0x7f,
            kill: 0x15,
            interrupt: 0x03,
            eof: 0x04,
        };
        let read = |input: &[u8]| read_line_with_keys(input, &keys);

        assert_eq!(read(b"token\nnext").unwrap(), "token");
        assert_eq!(read(b"token\r").unwrap(), "token");
        assert_eq!(read(b"token").unwrap(), "token");
        assert_eq!(read(b"tokx\x7fen\n").unwrap(), "token");
        assert_eq!(read("t\u{43b}\x7foken\n".as_bytes()).unwrap(), "token");
        assert_eq!(read(b"\x7f\x7ftoken\n").unwrap(), "token");
        assert_eq!(read(b"wrong\x15token\n").unwrap(), "token");
        assert_eq!(read(b"tok\x1aen\x1c\n").unwrap(), "token");
        assert_eq!(read(b"\x04").unwrap(), "");
        assert_eq!(read(b"token\x04next").unwrap(), "token");
        assert_eq!(
            read(b"tok\x03en\n").unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(
            read(b"\xff\n").unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}
