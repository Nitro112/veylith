//! cargo run -p veylith-game-library --example list -- "C:\Program Files (x86)\Steam"
fn main() {
    let root = std::env::args().nth(1).unwrap_or_else(|| r"C:\Program Files (x86)\Steam".into());
    let games = veylith_game_library::discover(Some(std::path::Path::new(&root)), &Default::default());
    for g in games {
        println!(
            "{:<16} {:<34} cover={} hero={} match={:?}",
            g.id,
            g.title,
            g.artwork.cover.is_some(),
            g.artwork.hero.is_some(),
            g.launch.match_prefix
        );
    }
}
