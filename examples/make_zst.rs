//! Вспомогательная утилита для тестов: сжимает файл в .zst.
//! cargo run --example make_zst -- ВХОД ВЫХОД

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let input = std::fs::File::open(&args[1])?;
    let output = std::fs::File::create(&args[2])?;
    zstd::stream::copy_encode(input, output, 3)
}
