use bens_chat_shared::Bot;
fn main() {
    let name = std::env::var("BENS_CHAT_USER").unwrap_or_else(|_| "t0".into());
    Bot::new(name).no_responce(|msg| {
        println!("msg: {}", msg.content);
    })
}
