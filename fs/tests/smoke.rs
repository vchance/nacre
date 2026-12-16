use nacre_fs::model::{Model, Op, observe};
use nacre_fs::*;

#[test]
fn smoke() {
    let mut fs = Fs::format(MemDevice::new(1024), FormatOptions::default()).unwrap();
    assert!(fs.check().unwrap().ok(), "{:?}", fs.check().unwrap().errors);
    let root = fs.root();
    let mut model = Model::new();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
    let ops = vec![
        Op::Mkdir { dir: "".into(), name: "d".into() },
        Op::CreateFile { dir: "d".into(), name: "small".into(), shift: 17 },
        Op::Write { path: "d/small".into(), offset: 0, data: b"hello".to_vec() },
        Op::CreateFile { dir: "".into(), name: "big".into(), shift: 12 },
        Op::Write { path: "big".into(), offset: 100, data: big.clone() },
        Op::SetAttr { path: "big".into(), name: "user.x".into(), value: Some(vec![1, 2, 3]) },
    ];
    let mut t = fs.begin();
    for op in &ops {
        assert_eq!(op.run(&mut fs, &mut t, &root), model.apply(op), "{op:?}");
    }
    fs.commit(t, Durability::Durable).unwrap();
    model.checkpointed(fs.info().sequence);
    assert_eq!(observe(&mut fs, &root).unwrap(), model.tree());
    let report = fs.check().unwrap();
    assert!(report.ok(), "{:#?}", report.errors);
    let scrub = fs.scrub().unwrap();
    assert!(scrub.errors.is_empty(), "{:?}", scrub.errors);

    let mut fs = Fs::open(fs.into_device(), OpenOptions::default()).unwrap();
    assert_eq!(observe(&mut fs, &root).unwrap(), model.tree());
    let ops = vec![
        Op::Truncate { path: "big".into(), size: 5000 },
        Op::Write { path: "big".into(), offset: 9000, data: vec![9; 10] },
        Op::Remove { dir: "d".into(), name: "small".into() },
    ];
    let mut t = fs.begin();
    for op in &ops {
        assert_eq!(op.run(&mut fs, &mut t, &root), model.apply(op), "{op:?}");
    }
    fs.commit(t, Durability::Durable).unwrap();
    model.checkpointed(fs.info().sequence);
    assert_eq!(observe(&mut fs, &root).unwrap(), model.tree());
    let old = fs.open_at(&root, 2).unwrap();
    assert_eq!(observe(&mut fs, &old).unwrap(), nacre_fs::model::tree_of(&model.commits[&2]));
    let report = fs.check().unwrap();
    assert!(report.ok(), "{:#?}", report.errors);
    println!("{report:?} {:?} {:?}", fs.info(), fs.usage());
    for _ in 0..6 {
        let mut t = fs.begin();
        let f = fs.lookup(Some(&mut t), &root, "big").unwrap();
        fs.write(&mut t, &f, 0, b"x").unwrap();
        fs.commit(t, Durability::Durable).unwrap();
        let report = fs.check().unwrap();
        assert!(report.ok(), "{:#?}", report.errors);
    }
    assert_eq!(fs.drop_commit(2).unwrap() > 0, true);
    fs.checkpoint().unwrap();
    let report = fs.check().unwrap();
    assert!(report.ok(), "{:#?}", report.errors);
    println!("{report:?} {:?} {:?}", fs.info(), fs.usage());
}
