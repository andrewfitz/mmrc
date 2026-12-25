//! A stand-in for one cargo: it starts each command it reads as its own child (so the
//! command's parent is this process) and prints the child's pid. A command is one line of
//! fields separated by tabs: the file its output goes to, the program, its arguments, each
//! `K=V` of `env:K=V` set first. Once its stdin ends, it waits for every child and exits 0.

use std::io::{BufRead, Write};
use std::process::{Command, Stdio};

fn main() {
    let mut children = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let mut f = line.split('\t');
        let out = std::fs::File::create(f.next().unwrap()).unwrap();
        let mut rest: Vec<&str> = f.collect();
        let env: Vec<(&str, &str)> = (rest.iter())
            .map_while(|a| a.strip_prefix("env:")?.split_once('='))
            .collect();
        rest.drain(..env.len());
        let child = Command::new(rest[0])
            .args(&rest[1..])
            .envs(env)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap();
        let mut o = std::io::stdout();
        writeln!(o, "{}", child.id()).unwrap();
        o.flush().unwrap();
        children.push(child);
    }
    for mut c in children {
        let _ = c.wait();
    }
}
