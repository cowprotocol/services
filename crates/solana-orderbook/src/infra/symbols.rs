//! Token symbols, read from the mints' on-chain metadata.

use {
    cow_settlement_interface::data::intent::ENCODED_NATIVE_SOL_TRANSFER,
    cow_solana_rpc::SolanaRPC,
    moka::sync::Cache,
    solana_sdk::{account::Account, pubkey::Pubkey},
    spl_token_2022_interface::{
        extension::{BaseStateWithExtensions, StateWithExtensions},
        state::Mint,
    },
    spl_token_metadata_interface::state::TokenMetadata,
    std::{collections::HashMap, sync::Arc, time::Duration},
};

/// The Metaplex token metadata program, which keeps the metadata of most SPL
/// Token mints.
const METAPLEX: Pubkey = Pubkey::from_str_const("metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s");

/// How long a mint's symbol is kept. Symbols almost never change.
const SYMBOL_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// How many mints the cache keeps.
const CACHE_CAPACITY: u64 = 10_000;

/// Reads and caches the symbols of mints.
#[derive(Clone)]
pub struct Symbols {
    rpc: Arc<SolanaRPC>,
    /// A mint's symbol, `None` for a mint without one.
    cache: Cache<Pubkey, Option<String>>,
}

impl Symbols {
    pub fn new(rpc: SolanaRPC) -> Self {
        Self {
            rpc: Arc::new(rpc),
            cache: Cache::builder()
                .max_capacity(CACHE_CAPACITY)
                .time_to_live(SYMBOL_TTL)
                .build(),
        }
    }

    /// The cached symbols of `mints`, `None` for a mint without one or one not
    /// read yet. Mints not read yet are read in the background, so the next
    /// call has them.
    pub fn of<const N: usize>(&self, mints: [Pubkey; N]) -> [Option<String>; N] {
        let unread: Vec<Pubkey> = mints
            .iter()
            .filter(|mint| **mint != ENCODED_NATIVE_SOL_TRANSFER && !self.cache.contains_key(*mint))
            .copied()
            .collect();
        if !unread.is_empty() {
            let symbols = self.clone();
            tokio::spawn(async move { symbols.read(&unread).await });
        }
        mints.map(|mint| match mint {
            // The EVM token info fetcher's name for the native token.
            ENCODED_NATIVE_SOL_TRANSFER => Some("NATIVE_ASSET".to_owned()),
            mint => self.cache.get(&mint).flatten(),
        })
    }

    /// Read the symbols of `mints` and their Metaplex metadata in one call.
    /// A failed read caches nothing.
    async fn read(&self, mints: &[Pubkey]) {
        let accounts = match self
            .rpc
            .multiple_accounts(
                mints
                    .iter()
                    .flat_map(|mint| [*mint, metaplex_address(mint)]),
            )
            .await
        {
            Ok(accounts) => accounts,
            Err(err) => {
                tracing::debug!(?err, "token symbols not read");
                return;
            }
        };
        for mint in mints {
            self.cache.insert(*mint, symbol(mint, &accounts));
        }
    }
}

/// The symbol of `mint` in the read `accounts`: the Token-2022 metadata
/// extension of the mint, else its Metaplex metadata.
fn symbol(mint: &Pubkey, accounts: &HashMap<Pubkey, Account>) -> Option<String> {
    let extension = accounts.get(mint).and_then(|account| {
        let state = StateWithExtensions::<Mint>::unpack(&account.data).ok()?;
        let metadata = state.get_variable_len_extension::<TokenMetadata>().ok()?;
        Some(metadata.symbol)
    });
    extension
        .or_else(|| {
            let account = accounts.get(&metaplex_address(mint))?;
            (account.owner == METAPLEX)
                .then(|| metaplex_symbol(&account.data))
                .flatten()
        })
        .map(|symbol| symbol.trim_matches(char::from(0)).trim().to_owned())
        .filter(|symbol| !symbol.is_empty())
}

/// The Metaplex metadata account of `mint`.
fn metaplex_address(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"metadata", METAPLEX.as_ref(), mint.as_ref()], &METAPLEX).0
}

/// The symbol in a Metaplex metadata account: after the key (1 byte), the
/// update authority and the mint (32 bytes each) and the name come the
/// symbol, each string a little-endian `u32` length and its bytes.
fn metaplex_symbol(data: &[u8]) -> Option<String> {
    let rest = data.get(1 + 32 + 32..)?;
    let (_name, rest) = borsh_string(rest)?;
    let (symbol, _) = borsh_string(rest)?;
    Some(symbol)
}

/// The string at the start of `data` and the bytes after it.
fn borsh_string(data: &[u8]) -> Option<(String, &[u8])> {
    let len = u32::from_le_bytes(data.get(..4)?.try_into().ok()?) as usize;
    let bytes = data.get(4..4usize.checked_add(len)?)?;
    Some((
        String::from_utf8_lossy(bytes).into_owned(),
        &data[4 + len..],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn borsh(value: &str) -> Vec<u8> {
        let mut bytes = (value.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(value.as_bytes());
        bytes
    }

    #[test]
    fn reads_a_padded_metaplex_symbol() {
        let mint = Pubkey::new_unique();
        let mut data = vec![4];
        data.extend_from_slice(&[0; 64]);
        data.extend(borsh("USD Coin\0\0\0\0"));
        data.extend(borsh("USDC\0\0\0\0\0\0"));
        let accounts = HashMap::from([(
            metaplex_address(&mint),
            Account {
                owner: METAPLEX,
                data,
                ..Default::default()
            },
        )]);
        assert_eq!(symbol(&mint, &accounts).as_deref(), Some("USDC"));
    }
}
