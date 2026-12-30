use super::{Getting, Ran, Running, Session, send};
use crate::{Desktop, Sink};
use std::sync::mpsc::{self, Receiver};
use thufur_guest_protocol::{
    MAX_STREAMS, StreamId,
    message::{Feature, FileResult, GetFile, MAX_OUTPUT, Message, Outcome, PutFile, Run},
    transfer::Bytes,
};
impl<D: Desktop> Session<D> {
    pub fn run(
        &mut self,
        program: &str,
        arguments: &[String],
        directory: Option<&str>,
    ) -> Result<(u32, Receiver<Ran>), &'static str> {
        self.files_allowed()?;
        if self.transfers.incoming() + 2 > MAX_STREAMS {
            return Err("The guest's agent is busy.");
        }
        let (output, errors) = (self.open_stream(), StreamId(self.next_stream));
        let id = self.next_run;
        let run = Run {
            program: program.into(),
            arguments: arguments.to_vec(),
            directory: directory.map(Into::into),
            output,
            errors,
        };
        let message = Message::Run { id, run };
        if message.validate().is_err() {
            self.next_stream = output.0;
            return Err("The program or its arguments are too long.");
        }
        self.open_stream();
        self.next_run = id.wrapping_add(1);
        let streams = [output, errors].map(|stream| {
            let bytes = Bytes::new(MAX_OUTPUT);
            self.transfers.receive_into(stream, Box::new(bytes.clone()));
            (stream, bytes, None)
        });
        let (done, ran) = mpsc::channel();
        self.runs.push(Running {
            id,
            streams,
            exit: None,
            done,
        });
        send(message, &mut self.output);
        Ok((id, ran))
    }

    /// Ends the program of request `id`, which still answers.
    pub fn kill(&mut self, id: u32) {
        if self.runs.iter().any(|running| running.id == id) {
            send(Message::Kill(id), &mut self.output);
        }
    }

    pub fn put_file(
        &mut self,
        path: &str,
        source: Box<dyn std::io::Read + Send>,
        size: u64,
    ) -> Result<Receiver<Result<u64, String>>, &'static str> {
        self.files_allowed()?;
        if self.transfers.outgoing() >= MAX_STREAMS {
            return Err("The guest's agent is busy.");
        }
        let id = self.next_run;
        let put = PutFile {
            path: path.into(),
            size,
            stream: StreamId(self.next_stream),
        };
        let message = Message::PutFile { id, put };
        message.validate().map_err(|_| "Not a guest file's path.")?;
        let stream = self.open_stream();
        self.next_run = id.wrapping_add(1);
        send(message, &mut self.output);
        self.transfers.send(stream, source);
        let (done, answer) = mpsc::channel();
        self.puts.push((id, done));
        Ok(answer)
    }

    pub fn get_file(
        &mut self,
        path: &str,
        sink: Sink,
    ) -> Result<Receiver<Result<u64, String>>, &'static str> {
        self.files_allowed()?;
        if self.transfers.incoming() >= MAX_STREAMS {
            return Err("The guest's agent is busy.");
        }
        let id = self.next_run;
        let get = GetFile {
            path: path.into(),
            stream: StreamId(self.next_stream),
        };
        let message = Message::GetFile { id, get };
        message.validate().map_err(|_| "Not a guest file's path.")?;
        let stream = self.open_stream();
        self.next_run = id.wrapping_add(1);
        self.transfers.receive_into(stream, sink);
        send(message, &mut self.output);
        let (done, answer) = mpsc::channel();
        self.gets.push(Getting {
            id,
            stream,
            result: None,
            outcome: None,
            done,
        });
        Ok(answer)
    }

    fn files_allowed(&self) -> Result<(), &'static str> {
        match self.allows(Feature::EXEC) {
            true => Ok(()),
            false => Err(
                "The guest's agent does not run programs or move files, or the machine does not allow it.",
            ),
        }
    }

    pub(super) fn open_stream(&mut self) -> StreamId {
        let stream = StreamId(self.next_stream);
        self.next_stream = self.next_stream.wrapping_add(2);
        stream
    }

    pub(super) fn finish_gets(&mut self) {
        self.gets.retain(|getting| {
            let (Some(result), Some(outcome)) = (&getting.result, getting.outcome) else {
                return true;
            };
            let answer = match (result, outcome) {
                (FileResult::Done(size), Outcome::Complete) => Ok(*size),
                (FileResult::Failed(reason), _) => Err(reason.clone()),
                (FileResult::Done(_), outcome) => Err(format!("The file stopped: {outcome:?}.")),
            };
            let _ = getting.done.send(answer);
            false
        });
    }

    pub(super) fn finish_runs(&mut self) {
        self.runs.retain(|running| {
            let (Some(exit), [(_, out, Some(_)), (_, err, Some(_))]) =
                (&running.exit, &running.streams)
            else {
                return true;
            };
            let _ = running.done.send(Ran {
                exit: exit.clone(),
                output: out.take(),
                errors: err.take(),
                timed_out: false,
            });
            false
        });
    }
}
