use std::io::{self, BufRead, Write};

use tinydb::{sql::executor::{Engine, QueryResult}, storage::paging::{buffer_pool::BufferPool, pager::Pager}};

fn main() {
  let path = std::env::args().nth(1).unwrap_or_else(|| "tiny.db".to_string());
  let pager = Pager::open(&path).unwrap_or_else(|e| {
    eprintln!("cannot open {path}: {e}");
    std::process::exit(1);
  });
  let pool = BufferPool::new(pager, 64);
  let mut engine = Engine::new(pool);

  let mut buf = String::new();
  print!("> ");
  io::stdout().flush().ok();
  for line in io::stdin().lock().lines().map_while(Result::ok) {
    buf.push_str(&line);
    buf.push('\n');

    if line == "exit" {
      break;
    }
    
    if buf.trim_end().ends_with(';') {
      match engine.execute_sql(&buf) {
        Ok(results) => results.iter().for_each(print_result),
        Err(e) => eprintln!("error: {e}"),
      }
      buf.clear();
    }
    print!("{}", if buf.is_empty() { "> " } else { "... " });
    io::stdout().flush().ok();
  }
 
  if let Err(e) = engine.close() {
    eprintln!("error closing database: {e}");
    std::process::exit(1);
  }
}

fn print_result(r: &QueryResult) {
  match r {
    QueryResult::Ok => println!("OK"),
    QueryResult::Affected(n) => println!("{n} row(s) affected"),
    QueryResult::Rows { columns, rows } => {
      println!("{}", columns.join(" | "));
      for row in rows {
        println!("{}", row.iter().map(|v| format!("{v:?}")).collect::<Vec<_>>().join(" | "));
      }
      println!("({} row(s))", rows.len());
    }
  }
}
