//! `sprk debug`: the debugger at a command prompt, with the game in a window (or headless).

use std::io::{BufRead, Write};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use sprk::debugger::{Debugger, Frame, Stop};
use sprk::emu::Gameboy;
use sprk::profile::FRAME;

use crate::window;

const HELP: &str = "commands:
  break <file>:<line> | <line> | <function>   stop there (b)
  delete [<n>]                                 remove breakpoint n, or all
  breakpoints                                  list them
  continue (c), step (s), next (n), finish (f) run, step into, over, or out
  pause                                        stop a running program (window only)
  print <expr> (p)                             a variable, field, element, or sum
  display <expr>, undisplay <n>                show an expression at every stop
  backtrace (bt), frame <n>, locals, registers  where the program is and what it holds
  where, help, quit (q)";

/// How long a command runs headless before it pauses: a minute of game time.
const HEADLESS_LIMIT: u64 = FRAME * 3600;

pub struct Repl {
    pub d: Debugger,
    displays: Vec<String>,
    /// The frame `print` and `locals` look in, counted from the innermost.
    frame: usize,
}

/// What a command leaves to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Then {
    Prompt,
    /// The program runs until it stops.
    Run,
    Quit,
}

impl Repl {
    pub fn new(d: Debugger) -> Repl {
        Repl {
            d,
            displays: Vec::new(),
            frame: 0,
        }
    }

    /// The source file a breakpoint names: a path or the end of one, or the program's file.
    fn file(&self, name: &str) -> Option<usize> {
        let name = name.replace('\\', "/");
        let files = &self.d.info.files;
        files.iter().position(|f| f.path == name).or_else(|| {
            files
                .iter()
                .position(|f| f.path.ends_with(&format!("/{name}")) || f.path == name)
        })
    }

    pub fn command(&mut self, line: &str) -> (String, Then) {
        let line = line.trim();
        let (cmd, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let arg = arg.trim();
        let text = match cmd {
            "" => return (String::new(), Then::Prompt),
            "help" | "h" => HELP.to_string(),
            "quit" | "q" | "exit" => return (String::new(), Then::Quit),
            "break" | "b" => self.break_at(arg),
            "delete" | "d" if arg.is_empty() => {
                self.d.clear_all();
                "deleted every breakpoint".into()
            }
            "delete" | "d" => match arg.parse() {
                Ok(id) if self.d.delete(id) => format!("deleted breakpoint {id}"),
                _ => format!("no breakpoint {arg}"),
            },
            "breakpoints" | "info" => {
                let list: Vec<String> = self
                    .d
                    .breakpoints()
                    .iter()
                    .map(|b| {
                        format!(
                            "{}: {}:{}",
                            b.id,
                            self.d.info.files[b.file].path,
                            b.line + 1
                        )
                    })
                    .collect();
                if list.is_empty() {
                    "no breakpoints".into()
                } else {
                    list.join("\n")
                }
            }
            "continue" | "c" | "run" | "r" => {
                self.d.cont();
                return (String::new(), Then::Run);
            }
            "step" | "s" => {
                self.d.step(true);
                return (String::new(), Then::Run);
            }
            "next" | "n" => {
                self.d.step(false);
                return (String::new(), Then::Run);
            }
            "finish" | "f" | "out" => {
                self.d.step_out();
                return (String::new(), Then::Run);
            }
            "pause" => {
                if self.d.running() {
                    self.d.pause();
                    return (self.stopped(Stop::Pause), Then::Prompt);
                }
                "the program is not running".into()
            }
            "print" | "p" => self.print(arg),
            "display" => {
                self.displays.push(arg.to_string());
                self.print(arg)
            }
            "undisplay" => match arg.parse::<usize>() {
                Ok(n) if (1..=self.displays.len()).contains(&n) => {
                    self.displays.remove(n - 1);
                    format!("stopped displaying {n}")
                }
                _ => format!("no display {arg}"),
            },
            "backtrace" | "bt" => self
                .d
                .frames()
                .iter()
                .enumerate()
                .map(|(i, f)| format!("#{i} {}", self.describe(f)))
                .collect::<Vec<_>>()
                .join("\n"),
            "frame" => match arg.parse::<usize>() {
                Ok(n) if n < self.d.frames().len() => {
                    self.frame = n;
                    format!("#{n} {}", self.describe(&self.d.frames()[n]))
                }
                _ => format!("no frame {arg}"),
            },
            "locals" => self.locals(),
            "registers" | "regs" => sprk::inspect::registers(&self.d.gb).join("\n"),
            "where" => self.d.location(),
            _ => format!("unknown command `{cmd}`; `help` lists them"),
        };
        (text, Then::Prompt)
    }

    fn break_at(&mut self, arg: &str) -> String {
        let made = match arg.rsplit_once(':') {
            Some((file, line)) => match (self.file(file), line.parse::<u32>()) {
                (Some(f), Ok(l)) if l > 0 => self.d.break_line(f, l - 1).cloned(),
                (None, _) => return format!("no file `{file}` in this program"),
                _ => return format!("`{line}` is not a line number"),
            },
            None => match arg.parse::<u32>() {
                Ok(l) if l > 0 => self.d.break_line(0, l - 1).cloned(),
                Ok(_) => return "lines start at 1".into(),
                Err(_) if arg.is_empty() => return "break where? `help` shows how".into(),
                Err(_) => self.d.break_fn(arg).cloned(),
            },
        };
        match made {
            Some(b) => format!(
                "breakpoint {} at {}:{}",
                b.id,
                self.d.info.files[b.file].path,
                b.line + 1
            ),
            None => format!("no code at `{arg}`"),
        }
    }

    fn selected(&self) -> Option<Frame> {
        let frames = self.d.frames();
        frames
            .get(self.frame.min(frames.len().saturating_sub(1)))
            .cloned()
    }

    fn print(&self, expr: &str) -> String {
        if expr.is_empty() {
            return "print what?".into();
        }
        let frame = self.selected();
        match self.d.eval(expr, frame.as_ref()) {
            Ok(v) => format!("{expr} = {}", self.d.show(&v)),
            Err(e) => format!("{expr}: {e}"),
        }
    }

    fn locals(&self) -> String {
        let Some(frame) = self.selected() else {
            return "no frame".into();
        };
        let vars = self.d.vars(&frame);
        if vars.is_empty() {
            return "no variables here (optimized code keeps none)".into();
        }
        vars.iter()
            .map(|v| {
                let value = sprk::debug::Value::At(v.ty.clone(), u32::from(v.addr));
                format!(
                    "{} {} = {}",
                    self.d.info.type_name(&v.ty),
                    v.name,
                    self.d.show(&value)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn describe(&self, f: &Frame) -> String {
        match f.pos {
            Some(p) => format!("{} at {}", f.name, self.d.info.describe(p)),
            None => f.name.clone(),
        }
    }

    /// What to say when the program stops: why, where, the line, and the displays.
    pub fn stopped(&mut self, stop: Stop) -> String {
        self.frame = 0;
        let at = self.d.location();
        let mut out = match stop {
            Stop::Breakpoint(id) => format!("breakpoint {id}, {at}"),
            Stop::Step => at.clone(),
            Stop::Pause => format!("paused at {at}"),
            Stop::Exited => return "the program finished".into(),
            Stop::Trapped => format!("trap: an array index was out of bounds at {at}"),
            Stop::Locked => format!("the CPU locked up on a bad opcode at {at}"),
        };
        if let Some(p) = self.d.frames().first().and_then(|f| f.pos) {
            let (file, line) = self.d.info.line_of(p);
            let f = &self.d.info.files[file];
            let start = f.lines.start(line).unwrap_or(0) as usize;
            let text = f.src[start..].lines().next().unwrap_or("");
            out.push_str(&format!("\n{:>5} | {text}", line + 1));
        }
        for (i, e) in self.displays.iter().enumerate() {
            out.push_str(&format!("\n{}: {}", i + 1, self.print(e)));
        }
        out
    }
}

fn prompt() {
    print!("(sprk) ");
    let _ = std::io::stdout().flush();
}

const INTRO: &str = "paused before the program starts: set breakpoints, then `continue`; `help` \
    lists the commands";

/// Runs the prompt on standard input with no window: each command runs to its end.
pub fn headless(mut repl: Repl) {
    println!("{INTRO}");
    prompt();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let (text, then) = repl.command(&line);
        if !text.is_empty() {
            println!("{text}");
        }
        match then {
            Then::Quit => return,
            Then::Run => {
                let stop = repl.d.finish(HEADLESS_LIMIT);
                println!("{}", repl.stopped(stop));
            }
            Then::Prompt => {}
        }
        prompt();
    }
}

/// The game in the window, commands from standard input.
struct Debugging {
    repl: Repl,
    lines: Receiver<String>,
    quit: bool,
}

impl window::Hooks for Debugging {
    fn machine(&mut self) -> &mut Gameboy {
        &mut self.repl.d.gb
    }

    fn advance(&mut self) {
        loop {
            match self.lines.try_recv() {
                Ok(line) => {
                    let (text, then) = self.repl.command(&line);
                    if !text.is_empty() {
                        println!("{text}");
                    }
                    match then {
                        Then::Quit => self.quit = true,
                        Then::Prompt => prompt(),
                        Then::Run => {}
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.quit = true;
                    break;
                }
            }
        }
        if let Some(stop) = self.repl.d.run(FRAME) {
            println!("{}", self.repl.stopped(stop));
            prompt();
        }
    }

    fn status(&mut self) -> Option<String> {
        Some(
            if self.repl.d.running() {
                "running"
            } else {
                "paused"
            }
            .into(),
        )
    }

    fn done(&mut self) -> bool {
        self.quit
    }
}

/// Runs the prompt with the game in a window until either closes.
pub fn windowed(repl: Repl, title: &str, save: &std::path::Path) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    println!("{INTRO}");
    prompt();
    let mut hooks = Debugging {
        repl,
        lines: rx,
        quit: false,
    };
    window::run(title, save, &mut hooks)
}
