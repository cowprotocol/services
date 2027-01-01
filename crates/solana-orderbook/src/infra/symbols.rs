//! Token symbols, read from the mints' on-chain metadata.

use {
    borsh::BorshDeserialize,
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
/// Token mints: <https://www.metaplex.com/docs/smart-contracts/token-metadata>
const METAPLEX: Pubkey = Pubkey::from_str_const("metaqbxxUerdq28cj1RbAWkYQm3ybzjb6a8bt518x1s");

/// The most characters kept of a symbol. Metaplex allows 10 bytes, but the
/// Token-2022 metadata extension sets no limit.
const MAX_SYMBOL_CHARS: usize = 32;

/// How long a mint's symbol is kept. Symbols almost never change.
const SYMBOL_TTL: Duration = Duration::from_hours(24);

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
        let accounts = self
            .rpc
            .multiple_accounts(
                mints
                    .iter()
                    .flat_map(|mint| [*mint, metaplex_address(mint)]),
            )
            .await;
        let accounts = match accounts {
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
/// extension of the mint, else its Metaplex metadata. A longer symbol is cut to
/// [`MAX_SYMBOL_CHARS`].
fn symbol(mint: &Pubkey, accounts: &HashMap<Pubkey, Account>) -> Option<String> {
    let extension = accounts.get(mint).and_then(|account| {
        let state = StateWithExtensions::<Mint>::unpack(&account.data).ok()?;
        let metadata = state.get_variable_len_extension::<TokenMetadata>().ok()?;
        Some(metadata.symbol)
    });
    let on_missing_extension = || {
        let account = accounts.get(&metaplex_address(mint))?;
        (account.owner == METAPLEX)
            .then(|| metaplex_symbol(&account.data))
            .flatten()
    };
    extension
        .or_else(on_missing_extension)
        .map(|symbol| {
            let symbol = symbol.trim_matches(char::from(0)).trim();
            symbol.chars().take(MAX_SYMBOL_CHARS).collect::<String>()
        })
        .filter(|symbol| !symbol.is_empty())
}

/// The Metaplex metadata account of `mint`.
fn metaplex_address(mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"metadata", METAPLEX.as_ref(), mint.as_ref()], &METAPLEX).0
}

/// The start of a Metaplex metadata account, up to the symbol.
#[derive(BorshDeserialize)]
struct MetaplexMetadata {
    _key: u8,
    _update_authority: [u8; 32],
    _mint: [u8; 32],
    _name: String,
    symbol: String,
}

/// The symbol in a Metaplex metadata account.
fn metaplex_symbol(data: &[u8]) -> Option<String> {
    let metadata = MetaplexMetadata::deserialize(&mut &data[..]).ok()?;
    Some(metadata.symbol)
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

    #[test]
    fn cuts_a_long_symbol_at_a_character() {
        let mint = Pubkey::new_unique();
        let mut data = vec![4];
        data.extend_from_slice(&[0; 64]);
        data.extend(borsh("name"));
        data.extend(borsh(&"é".repeat(MAX_SYMBOL_CHARS + 8)));
        let accounts = HashMap::from([(
            metaplex_address(&mint),
            Account {
                owner: METAPLEX,
                data,
                ..Default::default()
            },
        )]);
        assert_eq!(symbol(&mint, &accounts), Some("é".repeat(MAX_SYMBOL_CHARS)));
    }
}
