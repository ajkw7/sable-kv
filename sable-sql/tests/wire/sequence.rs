//! Sequences through both protocols.

use crate::client::{Client, run, run_with, with_server};

#[test]
fn sequences_work_over_the_wire() {
    with_server("sequence", |addr| {
        let (mut a, mut b) = (Client::connect(addr), Client::connect(addr));
        let reply = a.query(
            "CREATE SEQUENCE s START 5; ALTER SEQUENCE s INCREMENT 2; CREATE SEQUENCE r; DROP SEQUENCE r",
        );
        assert_eq!(
            reply.assert_ok().completed(),
            [
                "CREATE SEQUENCE",
                "ALTER SEQUENCE",
                "CREATE SEQUENCE",
                "DROP SEQUENCE"
            ]
        );
        assert_eq!(
            a.pipeline(&run_with("SELECT nextval($1)", &["s"])).rows(),
            ["5"]
        );
        assert_eq!(
            a.pipeline(&run_with("SELECT setval($1, $2, false)", &["s", "9"]))
                .rows(),
            ["9"]
        );
        assert_eq!(
            a.pipeline(&run("SELECT last_value, is_called FROM s"))
                .rows(),
            ["9|f"]
        );
        // `currval` belongs to the session, and a pipeline that fails keeps its numbers.
        assert_eq!(b.query("SELECT currval('s')").error().unwrap(), "55000");
        b.pipeline(&[run("SELECT nextval('s')"), run("SELECT 1/0")].concat());
        assert_eq!(b.value("SELECT currval('s')"), "9");
        assert_eq!(a.value("SELECT currval('s')"), "5");
        assert_eq!(a.value("SELECT nextval('s')"), "11");
        assert_eq!(
            a.pipeline(&run("CREATE SEQUENCE s")).error().unwrap(),
            "42P07"
        );
    });
}
