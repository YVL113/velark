// Shared only by the tests. The inputs are checked-in hex, never peer data.
pub(crate) fn hex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2));
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

pub(crate) struct Packet {
    pub pn: u64,
    pub frames: Vec<u8>,
    pub wire: Vec<u8>,
}

pub(crate) fn packets() -> ([u8; 32], [u8; 32], Vec<Packet>) {
    let mut lines = include_str!("../vectors/data.txt").lines();
    let split = hex(lines.next().unwrap()).try_into().unwrap();
    let hash = hex(lines.next().unwrap()).try_into().unwrap();
    let packets: Vec<_> = lines
        .map(|line| {
            let mut fields = line.split_whitespace();
            let pn = u64::from_str_radix(fields.next().unwrap(), 16).unwrap();
            let frames = hex(fields.next().unwrap());
            let wire = hex(fields.next().unwrap());
            assert_eq!(fields.next(), None);
            Packet { pn, frames, wire }
        })
        .collect();
    assert_eq!(packets.len(), 3);
    (split, hash, packets)
}

/// Parity frames of an unordered message with number 0. Its fragments are each filled
/// with one byte: the first line is the length of the last one, the second the bytes.
/// A row gives the frame header, the parity byte up to that length and the one after.
pub(crate) fn parity() -> (Vec<u8>, Vec<(u8, Vec<u8>)>) {
    let mut lines = include_str!("../vectors/parity.txt").lines();
    let last = usize::from_str_radix(lines.next().unwrap(), 16).unwrap();
    let fills = hex(lines.next().unwrap());
    let mut message = vec![];
    for (i, &fill) in fills.iter().enumerate() {
        let len = if i + 1 == fills.len() { last } else { 1120 };
        message.resize(message.len() + len, fill);
    }
    let rows = lines
        .map(|line| {
            let fields: Vec<_> = line.split_whitespace().map(hex).collect();
            let mut frame = fields[1].clone();
            frame.resize(frame.len() + last, fields[2][0]);
            frame.resize(fields[1].len() + 1120, fields[3][0]);
            (fields[0][0], frame)
        })
        .collect();
    (message, rows)
}

/// Frames by packet number.
pub(crate) type Numbered = Vec<(u64, Vec<u8>)>;

/// Three packets of one small frame each, then SUM frames over the first and the last,
/// by the number of the packet that carries them.
pub(crate) fn sums() -> (Numbered, Numbered) {
    let mut packets: Numbered = include_str!("../vectors/sum.txt")
        .lines()
        .map(|line| {
            let (pn, frame) = line.split_once(' ').unwrap();
            (u64::from_str_radix(pn, 16).unwrap(), hex(frame))
        })
        .collect();
    let sums = packets.split_off(3);
    (packets, sums)
}
