use std::{error::Error, fs, path::PathBuf};

pub fn run_format(
    file: PathBuf,
    write: bool,
    spaces: bool,
    indent_size: u32,
    check: bool,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use ide::formatting::{format_text_timed, FormattingConfig};

    let content = fs::read_to_string(&file)?;
    let file_size = content.len();
    let line_count = content.lines().count();

    if !check {
        eprintln!("Formatting: {:?}", file);
        eprintln!("File size: {} bytes, {} lines", file_size, line_count);
    }

    let config = if spaces {
        FormattingConfig::with_spaces(indent_size)
    } else {
        FormattingConfig::default()
    };

    let (result, parse_time, format_time) = format_text_timed(&content, &config);
    if !check {
        eprintln!("Parse time: {:?}", parse_time);
        eprintln!("Format time: {:?}", format_time);
        eprintln!("Total time: {:?}", parse_time + format_time);
    }

    if check {
        if result.text == content {
            return Ok(());
        }
        eprintln!("would reformat: {}", file.display());
        std::process::exit(1);
    }

    if write {
        fs::write(&file, &result.text)?;
        eprintln!("Written to: {:?}", file);
    } else {
        print!("{}", result.text);
    }

    Ok(())
}
