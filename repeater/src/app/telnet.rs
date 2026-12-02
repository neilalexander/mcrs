use super::AppContext;
use crate::platform::{Platform, Storage};
use defmt::info;
use embedded_io_async::Write as _;

const TELNET_PORT: u16 = 23;
const LINE_BUFFER_LEN: usize = 160;
const READ_TIMEOUT_SECONDS: u64 = 5 * 60;
const IAC: u8 = 255;

pub async fn serve<P: Platform, S: Storage>(
    stack: embassy_net::Stack<'_>,
    context: &AppContext<P, S>,
) -> ! {
    if !context.with_config(|config| config.wifi().telnet()).await {
        core::future::pending::<()>().await;
    }

    info!(
        "Wi-Fi: privileged CLI listening on telnet port {}",
        TELNET_PORT
    );
    let mut session_rx = [0u8; 512];
    let mut session_tx = [0u8; 1024];
    let mut incoming_rx = [0u8; 512];
    let mut incoming_tx = [0u8; 1024];
    let mut session_socket =
        embassy_net::tcp::TcpSocket::new(stack, &mut session_rx, &mut session_tx);
    let mut incoming_socket =
        embassy_net::tcp::TcpSocket::new(stack, &mut incoming_rx, &mut incoming_tx);
    accept_connection(&mut incoming_socket).await;
    core::mem::swap(&mut session_socket, &mut incoming_socket);
    info!("Wi-Fi: telnet CLI client connected");
    loop {
        let replaced = session_or_accept(&mut session_socket, &mut incoming_socket, context).await;
        session_socket.abort();
        let _ = session_socket.flush().await;
        if !replaced {
            accept_connection(&mut incoming_socket).await;
        }
        core::mem::swap(&mut session_socket, &mut incoming_socket);
        info!("Wi-Fi: telnet CLI client connected");
    }
}

async fn accept_connection(socket: &mut embassy_net::tcp::TcpSocket<'_>) {
    while socket.accept(TELNET_PORT).await.is_err() {}
}

async fn session_or_accept<P: Platform, S: Storage>(
    active: &mut embassy_net::tcp::TcpSocket<'_>,
    standby: &mut embassy_net::tcp::TcpSocket<'_>,
    context: &AppContext<P, S>,
) -> bool {
    match embassy_futures::select::select(
        handle_connection(active, context),
        standby.accept(TELNET_PORT),
    )
    .await
    {
        embassy_futures::select::Either::First(_) => false,
        embassy_futures::select::Either::Second(result) => result.is_ok(),
    }
}

async fn handle_connection<P: Platform, S: Storage>(
    socket: &mut embassy_net::tcp::TcpSocket<'_>,
    context: &AppContext<P, S>,
) -> Result<(), ()> {
    // WILL ECHO, WILL SUPPRESS-GO-AHEAD, DO SUPPRESS-GO-AHEAD.
    socket
        .write_all(&[IAC, 251, 1, IAC, 251, 3, IAC, 253, 3])
        .await
        .map_err(|_| ())?;
    socket
        .write_all(b"MCRS privileged CLI\r\n> ")
        .await
        .map_err(|_| ())?;

    let mut line = [0u8; LINE_BUFFER_LEN];
    let mut line_len = 0;
    let mut input = [0u8; 64];
    let mut telnet_bytes_left = 0u8;
    let mut last_was_cr = false;
    loop {
        let count = match embassy_futures::select::select(
            socket.read(&mut input),
            embassy_time::Timer::after_secs(READ_TIMEOUT_SECONDS),
        )
        .await
        {
            embassy_futures::select::Either::First(result) => result.map_err(|_| ())?,
            embassy_futures::select::Either::Second(()) => return Err(()),
        };
        if count == 0 {
            return Ok(());
        }
        for &byte in &input[..count] {
            if telnet_bytes_left > 0 {
                telnet_bytes_left -= 1;
                continue;
            }
            if byte == IAC {
                // Telnet WILL/WONT/DO/DONT commands are three bytes.
                telnet_bytes_left = 2;
                continue;
            }
            match byte {
                b'\r' | b'\n' if !(byte == b'\n' && last_was_cr) => {
                    last_was_cr = byte == b'\r';
                    socket.write_all(b"\r\n").await.map_err(|_| ())?;
                    let command = core::str::from_utf8(&line[..line_len]).unwrap_or("").trim();
                    line_len = 0;
                    if let Some(response) =
                        super::cli::handle_privileged_tcp_command(command, context).await
                    {
                        for output_line in response.text.lines() {
                            socket
                                .write_all(output_line.as_bytes())
                                .await
                                .map_err(|_| ())?;
                            socket.write_all(b"\r\n").await.map_err(|_| ())?;
                        }
                        socket.flush().await.map_err(|_| ())?;
                        if let Some(action) = response.post_reply {
                            action.execute(context);
                        }
                    }
                    socket.write_all(b"> ").await.map_err(|_| ())?;
                }
                b'\n' => last_was_cr = false,
                0x08 | 0x7f if line_len > 0 => {
                    last_was_cr = false;
                    line_len -= 1;
                    socket.write_all(b"\x08 \x08").await.map_err(|_| ())?;
                }
                byte if !byte.is_ascii_control() && line_len < line.len() => {
                    last_was_cr = false;
                    line[line_len] = byte;
                    line_len += 1;
                    socket.write_all(&[byte]).await.map_err(|_| ())?;
                }
                _ => last_was_cr = false,
            }
        }
    }
}
