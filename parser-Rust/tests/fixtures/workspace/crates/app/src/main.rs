mod handlers;

#[path = "custom.rs"]
mod custom;

use core_lib::config::Config;

fn main() {
    let cfg = Config {
        name: String::from("demo"),
    };
    println!("{}", handlers::run(cfg.name));
    println!("{}", custom::name());
}
