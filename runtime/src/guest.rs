// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use prost::Message;
use wasmi::{
    Caller, Engine, Instance, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder,
};

use onboard_skill_execution_sdk::wire::MAX_FRAME_BYTES;

pub(crate) struct GuestEngine {
    linker: Linker<Exchange>,
    limits: StoreLimits,
    fuel: u64,
}

struct Exchange {
    input: Vec<u8>,
    output: Option<Vec<u8>>,
    limits: StoreLimits,
}

pub(crate) struct Guest {
    instance: Instance,
    store: Store<Exchange>,
}

impl GuestEngine {
    pub(crate) fn new(
        memory_bytes: usize,
        table_elements: usize,
        fuel: u64,
    ) -> Result<Self, wasmi::Error> {
        let mut config = wasmi::Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        let mut linker = Linker::new(&engine);
        linker.func_wrap("onboard_skill_v1", "input_size", input_size)?;
        linker.func_wrap("onboard_skill_v1", "read_input", read_input)?;
        linker.func_wrap("onboard_skill_v1", "write_output", write_output)?;
        let limits = StoreLimitsBuilder::new()
            .memory_size(memory_bytes)
            .memories(1)
            .tables(1)
            .table_elements(table_elements)
            .instances(1)
            .build();
        Ok(Self {
            linker,
            limits,
            fuel,
        })
    }

    pub(crate) fn compile(&self, bytes: &[u8]) -> Result<Module, wasmi::Error> {
        let module = Module::new(self.linker.engine(), bytes)?;
        let guest = self.instantiate(&module)?;
        for name in ["skill_run", "effect_check"] {
            guest
                .instance
                .get_typed_func::<(), i32>(&guest.store, name)?;
        }
        if guest.instance.get_memory(&guest.store, "memory").is_none() {
            return Err(wasmi::Error::new("skill module must export its memory"));
        }
        Ok(module)
    }

    pub(crate) fn instantiate(&self, module: &Module) -> Result<Guest, wasmi::Error> {
        let mut store = Store::new(
            self.linker.engine(),
            Exchange {
                input: Vec::new(),
                output: None,
                limits: self.limits.clone(),
            },
        );
        store.limiter(|exchange| &mut exchange.limits);
        store.set_fuel(self.fuel)?;
        let instance = self
            .linker
            .instantiate(&mut store, module)?
            .ensure_no_start(&mut store)?;
        Ok(Guest { instance, store })
    }
}

impl Guest {
    pub(crate) fn call<I: Message, O: Message + Default>(
        &mut self,
        export: &str,
        input: &I,
    ) -> Result<O, wasmi::Error> {
        let exchange = self.store.data_mut();
        exchange.input.clear();
        input
            .encode(&mut exchange.input)
            .map_err(|err| wasmi::Error::new(err.to_string()))?;
        if exchange.input.len() > MAX_FRAME_BYTES {
            return Err(wasmi::Error::new("skill input exceeds the ABI size limit"));
        }
        let function = self
            .instance
            .get_typed_func::<(), i32>(&self.store, export)?;
        if function.call(&mut self.store, ())? != 0 {
            return Err(wasmi::Error::new("skill callback failed"));
        }
        let output = self
            .store
            .data_mut()
            .output
            .take()
            .ok_or_else(|| wasmi::Error::new("skill callback returned without a result"))?;
        O::decode(output.as_slice()).map_err(|err| wasmi::Error::new(err.to_string()))
    }
}

fn input_size(caller: Caller<'_, Exchange>) -> i32 {
    caller.data().input.len() as i32
}

fn guest_memory(caller: &Caller<'_, Exchange>) -> Result<Memory, wasmi::Error> {
    caller
        .get_export("memory")
        .and_then(wasmi::Extern::into_memory)
        .ok_or_else(|| wasmi::Error::new("skill ABI memory export is unavailable"))
}

fn read_input(
    mut caller: Caller<'_, Exchange>,
    pointer: u32,
    length: u32,
) -> Result<i32, wasmi::Error> {
    let memory = guest_memory(&caller)?;
    let (memory, exchange) = memory.data_and_store_mut(&mut caller);
    let start = pointer as usize;
    let range = start
        .checked_add(length as usize)
        .and_then(|end| memory.get_mut(start..end))
        .ok_or_else(|| wasmi::Error::new("skill ABI input destination is out of bounds"))?;
    if range.len() != exchange.input.len() {
        return Err(wasmi::Error::new("skill ABI input length does not match"));
    }
    range.copy_from_slice(&exchange.input);
    Ok(0)
}

fn write_output(
    mut caller: Caller<'_, Exchange>,
    pointer: u32,
    length: u32,
) -> Result<i32, wasmi::Error> {
    let memory = guest_memory(&caller)?;
    let (memory, exchange) = memory.data_and_store_mut(&mut caller);
    if exchange.output.is_some() || length as usize > MAX_FRAME_BYTES {
        return Err(wasmi::Error::new("invalid skill ABI output"));
    }
    let start = pointer as usize;
    let range = start
        .checked_add(length as usize)
        .and_then(|end| memory.get(start..end))
        .ok_or_else(|| wasmi::Error::new("skill ABI output source is out of bounds"))?;
    exchange.output = Some(range.to_vec());
    Ok(0)
}
