use std::{ops::Index, sync::Arc};
use objscript::{Host, Limits, Program as Script, compile, host::cli::CliHost, run};
use serde_json::{Value, json};
use wheel_core::{Program, ProgramError, ProgramOutcome, ProgramSource, Extensions};

pub fn register(ext: &mut Extensions) {
    ext.register_program("", Arc::new(ObjscriptProgram));
}

#[derive(Debug, Clone)]
pub struct ObjscriptProgram(ProgramSource);

impl ObjscriptProgram {
    fn new(s: ProgramSource) -> ObjscriptProgram {
        ObjscriptProgram(s)
    }
    
    fn to_objscript_program(&self, host: &dyn Host) -> Option<Script> {
        let raw: Value = serde_json::from_str(self.0.source.as_ref()?).ok()?;
        match compile(&raw, &[], host) {
            Ok(p) => Some(p),
            Err(_) => None
        }
    }

    fn parse_args(args: Vec<String>) -> Result<Value, ProgramError> {
        if args.len() == 0 { Ok(json!({})) } else {
            serde_json::to_value(args.index(0))
                .map_err(|_| ProgramError::Runtime 
                    { language: "objscript".to_string(), 
                    reason: "malformed arg string -- must be valid JSON object"
                        .to_string() }
                )
        }
    }
}

impl Program for ObjscriptProgram {
    fn language(&self) -> &str {
        "objscript"
    }
    
    fn source(&self) -> Option<&wheel_core::ProgramSource> {
        Some(&self.0)
    }
    
    fn run<'a>(
        &'a self,
        input: wheel_core::ProgramInput,
    ) -> wheel_core::BoxFuture<'a, Result<ProgramOutcome, ProgramError>>
    {
        Box::pin(async move {
            let mut host = CliHost;
            run(
                &self.to_objscript_program(&host)
                  .ok_or(wheel_core::ProgramError::NoSource 
                      { language: "objscript".to_string() })?,
                &mut host,
                &Self::parse_args(input.args)?,
                Limits::unlimited()
            ).map(|o| ProgramOutcome::success(o.value.render()))
            .map_err(|e| ProgramError::Failed 
                { language: "objscript".to_string(), exit_code: 1, 
                    stderr: e.to_json().to_string(), timed_out: false })
        })
    }
    fn run_ok<'a>(
        &'a self,
        input: wheel_core::ProgramInput,
    ) -> wheel_core::BoxFuture<'a, Result<ProgramOutcome, ProgramError>>
    {
        self.run(input)
    }
}