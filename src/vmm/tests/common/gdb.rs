use std::{
    io::{Read, Write},
    net::TcpStream,
    thread,
    time::{Duration, Instant},
};

pub struct Client(TcpStream);

impl Client {
    pub fn connect(port: u16) -> Self {
        let start = Instant::now();
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(30)))
                        .unwrap();
                    return Self(stream);
                }
                Err(_) if start.elapsed() < Duration::from_secs(5) => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        }
    }

    pub fn ask(&mut self, body: &str) -> String {
        let sum = body.bytes().fold(0u8, u8::wrapping_add);
        write!(self.0, "${body}#{sum:02x}").unwrap();
        self.answer()
    }

    fn answer(&mut self) -> String {
        let mut byte = [0];
        loop {
            self.0.read_exact(&mut byte).unwrap();
            if byte[0] == b'$' {
                break;
            }
        }
        let mut body = Vec::new();
        loop {
            self.0.read_exact(&mut byte).unwrap();
            if byte[0] == b'#' {
                break;
            }
            body.push(byte[0]);
        }
        self.0.read_exact(&mut [0; 2]).unwrap();
        self.0.write_all(b"+").unwrap();
        String::from_utf8(body).unwrap()
    }

    /// RIP, the seventeenth register.
    pub fn rip(&mut self) -> u64 {
        let registers = self.ask("g");
        u64::from_le_bytes(std::array::from_fn(|index| {
            let at = 16 * 16 + 2 * index;
            u8::from_str_radix(&registers[at..at + 2], 16).unwrap()
        }))
    }

    /// After FLD1, ST(0) follows the stack top. Data registers can change
    /// without letting the debugger change the execution mode.
    pub fn check_registers(&mut self) {
        let mut registers = self.ask("g");
        assert_eq!(&registers[328..348], "0000000000000080ff3f", "ST(0) is 1.0");
        registers.replace_range(552..568, "efcdab8967452301");
        assert_eq!(self.ask(&format!("G{registers}")), "OK");
        assert_eq!(self.ask("g"), registers, "XMM0 keeps its new value");
        let end = registers.len();
        registers.replace_range(end - 16.., "ffffffffffffffff");
        assert_eq!(self.ask(&format!("G{registers}")), "E01", "EFER stays");
    }
}
