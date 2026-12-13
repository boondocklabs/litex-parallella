#[cfg(unix)]
fn main() -> std::io::Result<()> {
    use parallella::hdmi_text::{HdmiTextBackend, DEVICE_PATH};
    use ratatui_core::{
        style::{Color, Style},
        terminal::Terminal,
    };
    use ratatui_widgets::{block::Block, paragraph::Paragraph};

    let path = std::env::args_os()
        .nth(1)
        .unwrap_or_else(|| DEVICE_PATH.into());
    let mut terminal = Terminal::new(HdmiTextBackend::open(path)?)?;
    terminal.draw(|frame| {
        let widget = Paragraph::new("Hello from Ratatui")
            .style(Style::new().fg(Color::LightCyan))
            .block(Block::bordered().title("Parallella HDMI text"));
        frame.render_widget(widget, frame.area());
    })?;
    Ok(())
}

#[cfg(not(unix))]
fn main() {
    eprintln!("The Parallella HDMI text device requires Linux.");
    std::process::exit(1);
}
