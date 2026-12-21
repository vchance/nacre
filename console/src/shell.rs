//! The shell's core: a command line, parsed into fixed buffers, and the
//! built-in commands over a [`System`] that the program implements with
//! system calls.

use core::fmt::Write;

/// The longest command line, the longest a console line can be.
pub const LINE: usize = crate::LINE;
/// The longest program name.
pub const NAME: usize = 32;
/// Bright green, then the default colours again for what is typed.
pub const PROMPT: &str = "\x1b[1;32m> \x1b[0m";
/// Around a line that says something went wrong: bright red. The line's text
/// stays in one piece between them.
pub const ERROR: &str = "\x1b[91m";
pub const PLAIN: &str = "\x1b[0m";

const HELP: &str = "help        this text
list        the programs, and those running
run <name>  start a program
end <n>     end a running program
stats       counters
Ctrl-C      to the running program
Ctrl-]      take the terminal back
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command<'a> {
    /// A blank line.
    Nothing,
    Help,
    List,
    Run(&'a str),
    End(u32),
    Stats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// Not UTF-8, or a control character.
    NotText,
    TooLong,
    Unknown,
    /// The command takes an argument and was given none.
    Missing,
    /// More words than the command takes.
    Extra,
    /// Not a program number.
    Number,
    /// A program name longer than [`NAME`].
    Name,
}

impl ParseError {
    pub fn message(self) -> &'static str {
        match self {
            ParseError::NotText => "not text",
            ParseError::TooLong => "line too long",
            ParseError::Unknown => "unknown command; try help",
            ParseError::Missing => "argument missing",
            ParseError::Extra => "too many arguments",
            ParseError::Number => "not a program number",
            ParseError::Name => "name too long",
        }
    }
}

/// Parses one line, without its `\n`. Words are separated by spaces or tabs.
pub fn parse(line: &[u8]) -> Result<Command<'_>, ParseError> {
    if line.len() > LINE {
        return Err(ParseError::TooLong);
    }
    let line = core::str::from_utf8(line).map_err(|_| ParseError::NotText)?;
    if line.chars().any(|c| c.is_control() && c != '\t') {
        return Err(ParseError::NotText);
    }
    let mut words = line.split([' ', '\t']).filter(|w| !w.is_empty());
    let Some(command) = words.next() else {
        return Ok(Command::Nothing);
    };
    let mut argument = || words.next().ok_or(ParseError::Missing);
    let parsed = match command {
        "help" => Command::Help,
        "list" => Command::List,
        "stats" => Command::Stats,
        "run" => {
            let name = argument()?;
            if name.len() > NAME {
                return Err(ParseError::Name);
            }
            Command::Run(name)
        }
        "end" => {
            let number = argument()?;
            if !number.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ParseError::Number);
            }
            Command::End(number.parse().map_err(|_| ParseError::Number)?)
        }
        _ => return Err(ParseError::Unknown),
    };
    match words.next() {
        Some(_) => Err(ParseError::Extra),
        None => Ok(parsed),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunError {
    NoSuchProgram,
    /// No memory, or no room for another program.
    NoRoom,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndError {
    NoSuchProgram,
    Failed,
}

/// What the shell can do, and where it prints (through [`Write`]).
pub trait System: Write {
    /// The name of the `index`th program there is to run; `None` past the
    /// last.
    fn program(&self, index: usize) -> Option<&str>;
    /// Calls `each` with the number and name of every running program.
    fn running(&mut self, each: &mut dyn FnMut(u32, &str));
    /// Starts a program and returns its number.
    fn run(&mut self, name: &str) -> Result<u32, RunError>;
    /// Reports the start of program `number`, after `run`. A system whose
    /// programs may write as soon as they run reports it itself, before they
    /// do, and does nothing here.
    fn announce(&mut self, number: u32) -> core::fmt::Result {
        writeln!(self, "started {number}")
    }
    /// Called once the start of program `number` has been reported: a system
    /// that lends it the terminal waits here until it has it back.
    fn foreground(&mut self, _number: u32) -> core::fmt::Result {
        Ok(())
    }
    fn end(&mut self, number: u32) -> Result<(), EndError>;
    /// Prints the counters.
    fn stats(&mut self) -> core::fmt::Result;
}

/// The most running programs `list` shows.
const LISTED: usize = 32;

/// Carries out one parsed line. An error is one of printing only.
pub fn execute(
    line: Result<Command<'_>, ParseError>,
    system: &mut impl System,
) -> core::fmt::Result {
    match line {
        Err(error) => complain(system, format_args!("{}", error.message())),
        Ok(Command::Nothing) => Ok(()),
        Ok(Command::Help) => system.write_str(HELP),
        Ok(Command::List) => list(system),
        Ok(Command::Run(name)) => match system.run(name) {
            Ok(number) => {
                system.announce(number)?;
                system.foreground(number)
            }
            Err(RunError::NoSuchProgram) => complain(system, format_args!("no such program")),
            Err(RunError::NoRoom) => complain(system, format_args!("no room to start it")),
            Err(RunError::Failed) => complain(system, format_args!("could not start it")),
        },
        Ok(Command::End(number)) => match system.end(number) {
            Ok(()) => writeln!(system, "ended {number}"),
            Err(EndError::NoSuchProgram) => complain(system, format_args!("no program {number}")),
            Err(EndError::Failed) => complain(system, format_args!("could not end it")),
        },
        Ok(Command::Stats) => system.stats(),
    }
}

/// Prints a line that says something went wrong.
fn complain(system: &mut impl System, what: core::fmt::Arguments<'_>) -> core::fmt::Result {
    writeln!(system, "{ERROR}{what}{PLAIN}")
}

fn list(system: &mut impl System) -> core::fmt::Result {
    system.write_str("programs:\n")?;
    let mut index = 0;
    loop {
        // The name borrows the system, which also prints it: copy it out.
        let mut name = [0; NAME];
        let Some(full) = system.program(index) else {
            break;
        };
        let mut len = full.len().min(NAME);
        while !full.is_char_boundary(len) {
            len -= 1;
        }
        name[..len].copy_from_slice(&full.as_bytes()[..len]);
        if let Ok(name) = core::str::from_utf8(&name[..len]) {
            writeln!(system, "  {name}")?;
        }
        index += 1;
    }
    system.write_str("running:\n")?;
    let mut entries = [(0, [0u8; NAME], 0); LISTED];
    let mut count = 0;
    system.running(&mut |number, full| {
        if let Some(entry) = entries.get_mut(count) {
            let mut len = full.len().min(NAME);
            while !full.is_char_boundary(len) {
                len -= 1;
            }
            entry.0 = number;
            entry.1[..len].copy_from_slice(&full.as_bytes()[..len]);
            entry.2 = len;
            count += 1;
        }
    });
    for (number, name, len) in &entries[..count] {
        if let Ok(name) = core::str::from_utf8(&name[..*len]) {
            writeln!(system, "  {number} {name}")?;
        }
    }
    Ok(())
}

/// Gathers the pieces reads give into lines and carries them out.
pub struct Shell {
    line: [u8; LINE],
    len: usize,
    /// The line has overflowed: discard up to its end.
    overflowed: bool,
}

impl Default for Shell {
    fn default() -> Self {
        Self::new()
    }
}

impl Shell {
    pub const fn new() -> Self {
        Shell {
            line: [0; LINE],
            len: 0,
            overflowed: false,
        }
    }

    /// Prints the first prompt.
    pub fn start(&mut self, system: &mut impl System) -> core::fmt::Result {
        system.write_str(PROMPT)
    }

    /// Takes the data of one read. Each line ended in it is carried out and
    /// followed by a prompt.
    pub fn input(&mut self, bytes: &[u8], system: &mut impl System) -> core::fmt::Result {
        for &byte in bytes {
            if byte == b'\n' {
                let line = if self.overflowed {
                    Err(ParseError::TooLong)
                } else {
                    parse(&self.line[..self.len])
                };
                let done = execute(line, system);
                self.len = 0;
                self.overflowed = false;
                done?;
                system.write_str(PROMPT)?;
            } else if self.len < LINE {
                self.line[self.len] = byte;
                self.len += 1;
            } else {
                self.overflowed = true;
            }
        }
        Ok(())
    }

    /// The read was interrupted: forget the part of a line and start again.
    /// The console has already moved to a new line.
    pub fn interrupted(&mut self, system: &mut impl System) -> core::fmt::Result {
        self.len = 0;
        self.overflowed = false;
        system.write_str(PROMPT)
    }
}
