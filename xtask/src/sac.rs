use std::env;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Console {
    input: File,
    output: File,
}

impl Console {
    fn open(directory: &Path) -> Result<Self> {
        let fifo = directory.join("serial.in");
        if !fifo.metadata()?.file_type().is_fifo() {
            return Err("serial.in is not a FIFO".into());
        }
        let input = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo)?;
        let output = File::open(directory.join("run.log"))?;
        Ok(Self { input, output })
    }

    fn send(&mut self, command: &str) -> Result<()> {
        self.output.seek(SeekFrom::End(0))?;
        self.input.write_all(command.as_bytes())?;
        self.input.write_all(b"\r")?;
        Ok(())
    }

    fn wait(&mut self, expected: &str, mut complete: impl FnMut(&str) -> bool) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut data = Vec::new();
        loop {
            self.output.read_to_end(&mut data)?;
            let text = screen(&data);
            if complete(&text) {
                return Ok(text);
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out waiting for {expected}").into());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn exchange(&mut self, command: &str, prompt: &str) -> Result<String> {
        self.send(command)?;
        self.wait(prompt, |text| text.contains(prompt))
    }

    fn login(&mut self, user: &str, password: &str) -> Result<()> {
        self.exchange("", "SAC>")?;
        // The previous `SAC>` prompt is already on screen, so wait for the
        // channel announcement itself rather than a prompt.
        let response = self.exchange("cmd", "Channel: Cmd")?;
        let channel = response
            .split_whitespace()
            .find(|word| word.starts_with("Cmd"))
            .ok_or("SAC did not report a command channel")?;
        self.exchange(&format!("ch -sn {channel}"), "Use any other key")?;
        self.exchange("", "Username")?;
        self.exchange(user, "Domain")?;
        self.exchange(".", "Password")?;
        self.send(password)?;
        let response = self.wait("login result", |text| {
            text.contains("Unable to authenticate") || command_prompt(text)
        })?;
        if response.contains("Unable to authenticate") {
            return Err("login failed; no retry attempted".into());
        }
        Ok(())
    }

    fn command(&mut self, command: &str, raw: bool) -> Result<String> {
        let prefix = if raw { "" } else { " " };
        self.send(&format!("{prefix}{command}"))?;
        let mut previous = String::new();
        let mut changed = Instant::now();
        self.wait("console output", |text| {
            if text != previous {
                previous = text.to_owned();
                changed = Instant::now();
            }
            !text.is_empty() && changed.elapsed() >= Duration::from_secs(2)
        })
    }
}

fn command_prompt(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        line.contains(":\\") && line.ends_with('>')
    })
}

pub(crate) fn serial_output(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    for line in data.split_inclusive(|byte| *byte == b'\n') {
        let trace = [
            "pl011:",
            "slirp:",
            "virtio-net:",
            "gic:",
            "gic msi ",
            "exits/s:",
        ]
        .iter()
        .filter_map(|prefix| {
            line.windows(prefix.len())
                .position(|part| part == prefix.as_bytes())
        })
        .min();
        output.extend_from_slice(&line[..trace.unwrap_or(line.len())]);
    }
    output
}

fn screen(data: &[u8]) -> String {
    let mut parser = vt100::Parser::default();
    parser.process(&serial_output(data));
    parser.screen().contents()
}

pub fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<_> = args.collect();
    match args.as_slice() {
        [mode] if mode == "--login" => {}
        [command] if !command.starts_with("--") => {}
        [mode, _] if mode == "--raw" => {}
        _ => return Err("usage: cargo xtask sac COMMAND | --login | --raw COMMAND".into()),
    }
    let directory = env::var_os("SERIALS_LOG_DIR").unwrap_or_else(|| "vm/logs".into());
    let mut console = Console::open(Path::new(&directory))?;
    match args.as_slice() {
        [mode] if mode == "--login" => {
            let user = env::var("SERIALS_SAC_USER").unwrap_or_else(|_| "serials".into());
            let password = env::var("SERIALS_SAC_PASSWORD").unwrap_or_else(|_| "serials".into());
            console.login(&user, &password)?;
            println!("logged in as {user}");
        }
        [command] => println!("{}", console.command(command, false)?),
        [_, command] => println!("{}", console.command(command, true)?),
        _ => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traces_between_serial_fragments_preserve_readiness() {
        let serial = serial_output(
            b"EVENT: The CMslirp: #181 command\nslirp: #182 command\nD command is now available.\r\nSAC>",
        );
        assert_eq!(serial, b"EVENT: The CMD command is now available.\r\nSAC>");
        assert!(screen(&serial).contains("The CMD command is now available."));
    }

    #[test]
    fn terminal_redraws_replace_previous_text() {
        assert_eq!(screen(b"old\r\x1b[2Knew"), "new");
        assert_eq!(screen(b"old\x1b[2J\x1b[Hnew"), "new");
    }

    #[test]
    fn traces_do_not_enter_the_console_screen() {
        let output = b"hello\r\nslirp: packet\npl011: read 0x10\n\
                       virtio-net: tx 60 frames/s\nworld";
        assert_eq!(screen(output), "hello\nworld");
        assert_eq!(screen(b"gic settings\r\n"), "gic settings");
        assert_eq!(screen(b"gicd output"), "gicd output");
    }

    #[test]
    fn authentication_messages_are_not_command_prompts() {
        assert!(!command_prompt("SAC>"));
        assert!(!command_prompt("Unable to authenticate"));
        assert!(command_prompt("Microsoft Windows\nC:\\Windows>"));
    }
}
