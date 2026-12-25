//! The record a command leaves of itself in a lock file. Alone in its file: it forks.

use std::os::unix::process::CommandExt;
use std::path::Path;

use kr_resource::{CommandRecord, command_is_alive};
use serde_json::{Value, json};

fn read(file: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

#[test]
fn a_command_notes_itself_before_it_starts() {
    let dir = tempfile::tempdir().unwrap();
    for holder in [
        json!({ "task": "a longer name", "child_pid": null }),
        json!({}),
    ] {
        let file = dir.path().join("slot.lock");
        std::fs::write(&file, holder.to_string()).unwrap();
        let record = CommandRecord::new(&file, &holder).unwrap();
        assert!(!command_is_alive(&file));
        let noted = record.clone();
        // One that could not start leaves its record, which may be longer.
        std::fs::write(&file, format!("{{\"child_pid\":null{}}}", " ".repeat(200))).unwrap();
        let mut command = std::process::Command::new("sleep");
        command.arg("30").process_group(0);
        // SAFETY: it is made for this.
        unsafe {
            command.pre_exec(move || {
                noted.note_this_process();
                Ok(())
            });
        }
        // It is there as soon as the command is.
        let mut command = command.spawn().unwrap();
        let written = read(&file);
        assert_eq!(written["child_pid"], command.id());
        let started = kr_process::start_time(command.id());
        assert_eq!(written["child_started"].as_u64(), started);
        // As the parent would write it.
        let same = kr_resource::RunningCommand::of(command.id());
        for (field, value) in serde_json::to_value(same).unwrap().as_object().unwrap() {
            assert!(
                !value.is_null() && written[field] == *value,
                "{field}: {written}"
            );
        }
        assert_eq!(written["task"], holder["task"]);
        assert!(command_is_alive(&file));
        command.kill().unwrap();
        command.wait().unwrap();
        assert!(!command_is_alive(&file), "gone, though the record is there");
        record.note_the_end().unwrap();
        assert_eq!(read(&file)["child_pid"], Value::Null);
        assert_eq!(read(&file)["task"], holder["task"]);
    }
}
