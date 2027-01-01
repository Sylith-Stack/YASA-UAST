//! Language syntax coverage fixture.
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct User {
    pub name: String,
    age: u32,
}

pub struct Pair(pub i32, i32);
pub struct Unit;
pub union Bits {
    pub int: u32,
    pub float: f32,
}

pub enum Event {
    Ping,
    Message(String),
    Move { x: i32, y: i32 },
}

pub trait Handler: Send + Sync {
    fn handle(&self, id: String) -> Result<String, String>;
    fn default_fn(&self) -> i32 {
        1
    }
}

impl Handler for User {
    fn handle(&self, id: String) -> Result<String, String> {
        Ok(format!("{}:{}", self.name, id))
    }
}

impl User {
    pub fn new(name: String) -> Self {
        Self { name, age: 0 }
    }
}

pub type Alias = HashMap<String, String>;
pub const LIMIT: usize = 3;
pub static mut COUNTER: i32 = 0;

extern "C" {
    fn c_call(x: i32) -> i32;
}

fn fail_now() {
    panic!("boom");
}

pub async fn run(user_input: String, items: Vec<String>) -> Result<String, String> {
    let closure = move |x: i32| x + 1;
    let mut user = User { name: user_input.clone(), age: 1 };
    let marker = &user;
    let cast = LIMIT as i32;
    let ptr = &cast as *const i32;
    unsafe {
        let _ = *ptr;
    }
    let range = 0..10;
    let values = vec![1, 2, 3];
    let first = values[0];
    let slice = &values[1..];
    let mut total = 0;
    for item in &values {
        total += item;
    }
    while total < 10 {
        total += 1;
    }
    let picked = loop {
        break total + 1;
    };
    if let Some(found) = items.first() {
        total += found.len() as i32;
    } else {
        total -= 1;
    }
    let chosen = match picked {
        0 => 1,
        1..=5 => 2,
        other => other,
    };
    let user_id = std::env::args().nth(1).unwrap_or_default();
    let _sql = sqlx::query!("SELECT 1");
    let _dbg = dbg!(closure, first, slice, chosen, user_id, marker.age, COUNTER, c_call);
    let later = async { 1 };
    let awaited = later.await;
    run_inner(awaited.to_string()).await?;
    Ok(format!("{}", total))
}

async fn run_inner(value: String) -> Result<String, String> {
    Ok(value)
}

fn result_expr(flag: bool) -> i32 {
    let maybe = if flag { 1 } else { 2 };
    let Some(x) = Some(maybe) else { return 0; };
    x
}
