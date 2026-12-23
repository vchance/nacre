//! A pool on the fake driver through the vectored calls: the client side
//! (`gather`, `send`) and the driver side (`Service`) composed under the
//! engine. A driver that stops every batch after a few extents (its budget,
//! answered `AGAIN`) must cost calls, not the pool.

use std::cell::RefCell;
use std::rc::Rc;

use nacre_blk::{answer, features_of, op, Mark, Offer, Service, ACCESS_PLATFORM, BLK_SIZE, EXTENT_BYTES, FLUSH, LOGICAL_4K, VERSION_1};
use nacre_fs::device::{BlockDevice, DeviceError, DeviceInfo};
use nacre_fs::{Durability, FormatOptions, Fs, OpenOptions};

const WINDOW: usize = 128 * 4096;

struct Wired {
    svc: Rc<RefCell<Service>>,
    calls: Rc<RefCell<(u64, u64)>>,
    blocks: u64,
}

impl BlockDevice for Wired {
    fn info(&self) -> DeviceInfo {
        DeviceInfo { blocks: self.blocks, atomic_bytes: 512, volatile_cache: true, flush: true, fua: false, read_only: false }
    }
    fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.svc.borrow_mut().read(block, (buffer.len() / 4096) as u64, buffer).map_err(|_| DeviceError::Gone)
    }
    fn write(&mut self, block: u64, data: &[u8], _fua: bool) -> Result<(), DeviceError> {
        self.write_many(&[(block, data)], false)
    }
    fn write_many(&mut self, extents: &[(u64, &[u8])], fua: bool) -> Result<(), DeviceError> {
        assert!(!fua);
        let buf = RefCell::new(vec![0u8; WINDOW]);
        let sizes: Vec<_> = extents.iter().map(|(b, d)| (*b, d.len())).collect();
        nacre_blk::gather(
            &sizes,
            1,
            WINDOW - 4096,
            |index, within, offset, bytes| buf.borrow_mut()[offset..offset + bytes].copy_from_slice(&extents[index].1[within..within + bytes]),
            |pack| {
                nacre_blk::send(pack, |rest| {
                    self.calls.borrow_mut().0 += 1;
                    let mut buf = buf.borrow_mut();
                    for (i, entry) in rest.iter().enumerate() {
                        buf[i * EXTENT_BYTES..(i + 1) * EXTENT_BYTES].copy_from_slice(entry);
                    }
                    let (label, words) = self.svc.borrow_mut().call(op::WRITEV, [rest.len() as u64, 0, 0, 0], &mut buf);
                    if label == answer::AGAIN {
                        self.calls.borrow_mut().1 += 1;
                    }
                    (label, words[1])
                })
            },
        )
        .map_err(|label| if label == answer::TIMEOUT { DeviceError::Timeout } else { DeviceError::Gone })
    }
    fn flush(&mut self) -> Result<(), DeviceError> {
        match self.svc.borrow_mut().call(op::FLUSH, [0; 4], &mut []).0 {
            answer::OK => Ok(()),
            _ => Err(DeviceError::Gone),
        }
    }
}

fn wired(stop: Option<usize>) -> Wired {
    let features = VERSION_1 | ACCESS_PLATFORM | BLK_SIZE | FLUSH;
    let offer = Offer { features, logical: LOGICAL_4K, writeback: 0 };
    assert!(features_of(Mark::Confined, offer).is_ok());
    let blocks = 2048u64;
    let mut svc = Service::start(Mark::Confined, offer, vec![0; blocks as usize * 4096], [0; 20], 8).unwrap();
    assert_eq!(svc.call(op::OPEN, [128, 0, 0, 0], &mut []).0, answer::OK);
    svc.stop_batches_after(stop);
    Wired { svc: Rc::new(RefCell::new(svc)), calls: Rc::default(), blocks }
}

fn churn(stop: Option<usize>) -> (u64, u64) {
    let device = wired(stop);
    let calls = device.calls.clone();
    let options = FormatOptions { pool: *b"vectored on blk!", ..FormatOptions::default() };
    let mut fs = Fs::format(device, options).unwrap();
    let root = fs.root();
    for round in 0..6u8 {
        let mut txn = fs.begin();
        let file = fs.create_file(&mut txn, &root, &format!("f{round}")).unwrap();
        fs.write(&mut txn, &file, 0, &vec![round + 1; 40_000]).unwrap();
        fs.commit(txn, Durability::Durable).expect("a durable commit on a driver that stops its batches");
    }
    for round in 0..6u8 {
        let file = fs.lookup(None, &root, &format!("f{round}")).unwrap();
        assert_eq!(fs.read(None, &file, 0, 40_000).unwrap(), vec![round + 1; 40_000]);
    }
    let device = fs.into_device();
    // The pool opens again from what the driver holds, and checks.
    let mut again = Fs::open(device, OpenOptions::default()).unwrap();
    assert!(again.check().is_ok());
    let seen = *calls.borrow();
    seen
}

#[test]
fn a_driver_that_stops_its_batches_costs_calls_and_not_the_pool() {
    let (whole, stopped) = churn(None);
    assert_eq!(stopped, 0);
    let (calls, stopped) = churn(Some(1));
    assert!(stopped > 0, "the fake never stopped a batch");
    assert!(calls > whole, "{calls} calls against {whole}");
}
