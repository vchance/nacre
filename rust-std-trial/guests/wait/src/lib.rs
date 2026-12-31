wit_bindgen::generate!({ path: "../wit", world: "wait" });

struct Wait;

impl Guest for Wait {
    /// Two pauses under way together, 200 ms and 100 ms. Returns the one that ended first: 100.
    async fn run() -> u32 {
        let order = std::cell::RefCell::new(Vec::new());
        let long = async {
            pause(200).await;
            order.borrow_mut().push(200u32);
        };
        let short = async {
            pause(100).await;
            order.borrow_mut().push(100u32);
        };
        futures::future::join(long, short).await;
        let first = order.borrow()[0];
        first
    }
}

export!(Wait);
