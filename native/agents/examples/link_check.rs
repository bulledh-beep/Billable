//! Check the live take-over link against a real browser: reads an SDP offer
//! from the file in argv[1], writes the answer to argv[2], then sends a
//! picture (argv[3]) every 200 ms and prints the inputs that come back.
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let offer = std::fs::read_to_string(&args[1]).expect("offer");
    let (link, answer) = billable_agents::rtc::Link::answer(&offer).expect("answer");
    std::fs::write(&args[2], answer).expect("write answer");
    let jpeg = std::fs::read(&args[3]).expect("picture");
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until && !link.dead() {
        if link.open() {
            link.send(jpeg.clone(), 1040, 1390);
        }
        for input in link.inputs() {
            println!("input {input}");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("open={} dead={}", link.open(), link.dead());
}
