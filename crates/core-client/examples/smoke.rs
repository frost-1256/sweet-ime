use sweet_core_client::RemoteConverter;
use sweet_engine::ConverterApi;

fn main() {
    let converter = RemoteConverter::new();
    println!("available: {}", converter.is_available());
    let conversions = converter.convert("かんじ", &[], 3);
    let surfaces: Vec<String> = conversions.iter().map(|c| c.surface()).collect();
    println!("candidates: {surfaces:?}");
    converter.learn("かんじ", "漢字");
    println!(
        "learned: {:?}",
        converter
            .convert("かんじ", &[], 1)
            .first()
            .map(|c| c.surface())
    );
    converter.shutdown();
}
