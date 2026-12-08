use std::env;
use std::path::Path;
use std::time::Instant;

use flutter_rust_ocr::engine::{decode_image_with_exif, EngineConfig, OcrEngine};
use flutter_rust_ocr::quality::QualityAnalyzer;

fn main() {
    let args: Vec<String> = env::args().collect();

    // Default to sample image or first argument
    let default_path = "../example/assets/facture_test_ocr.jpg";
    let img_path = if args.len() > 1 {
        &args[1]
    } else if Path::new(default_path).exists() {
        default_path
    } else {
        println!("Usage: cargo run --example test_ocr <chemin_vers_image.png/jpg>");
        return;
    };

    println!("============================================================");
    println!("      TEST DU MOTEUR RUST OCR EN LIGNE DE COMMANDE          ");
    println!("============================================================");
    println!("Chargement de l'image : {}", img_path);

    let raw_bytes = match std::fs::read(img_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Erreur lors de la lecture de l'image : {}", e);
            return;
        }
    };
    let img = match decode_image_with_exif(&raw_bytes) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("Erreur lors de l'ouverture de l'image : {}", e);
            return;
        }
    };

    let (w, h) = (img.width(), img.height());
    println!("Dimensions : {}x{} pixels", w, h);

    // 1. Analyse de la qualité
    println!("\n[1/2] Analyse de la qualité de l'image...");
    let quality = QualityAnalyzer::analyze(&img);
    println!("  - Netteté    : {:.1} %", quality.blur_score * 100.0);
    println!("  - Luminosité : {:.1} %", quality.brightness_score * 100.0);
    println!("  - Contraste  : {:.1} %", quality.contrast_score * 100.0);
    println!("  - Acceptable : {}", if quality.is_acceptable { "OUI" } else { "NON" });

    // 2. Reconnaissance OCR
    println!("\n[2/2] Exécution de la reconnaissance OCR...");
    let start = Instant::now();
    let engine = OcrEngine::new(EngineConfig::default());
    let result = match engine.recognize(&img) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Erreur lors de la reconnaissance OCR : {}", e);
            return;
        }
    };
    let duration = start.elapsed();

    println!("Temps de traitement : {:.2} ms", duration.as_secs_f64() * 1000.0);
    println!("Nombre de blocs de texte détectés : {}", result.blocks.len());

    println!("\n------------------ TEXTE EXTRAIT ------------------");
    if result.text.trim().is_empty() {
        println!("(Aucun texte détecté)");
    } else {
        println!("{}", result.text);
    }
    println!("---------------------------------------------------");
}
