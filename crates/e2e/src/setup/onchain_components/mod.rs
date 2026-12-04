use {
    crate::setup::{DeployedContracts, deploy::Contracts},
    ::alloy::{
        network::{Ethereum, NetworkWallet, TransactionBuilder},
        primitives::{Address, U256, keccak256},
        providers::{
            Provider,
            ext::{AnvilApi, ImpersonateConfig},
        },
        rpc::types::TransactionRequest,
        signers::local::PrivateKeySigner,
    },
    app_data::Hook,
    contracts::{
        ERC20,
        ERC20Mintable,
        GPv2AllowListAuthentication::GPv2AllowListAuthentication,
        test::{CowProtocolToken, FiatTokenV2_2},
    },
    ethrpc::alloy::{CallBuilderExt, EvmProviderExt, ProviderSignerExt},
    hex_literal::hex,
    model::{
        DomainSeparator,
        signature::{EcdsaSignature, EcdsaSigningScheme},
    },
    number::units::EthUnit,
    shared::web3::Web3,
    std::{borrow::BorrowMut, ops::Deref},
};

pub mod alloy;
pub mod safe;

#[derive(Clone, Debug)]
pub struct TestAccount {
    pub signer: PrivateKeySigner,
}

impl TestAccount {
    pub fn address(&self) -> Address {
        self.signer.address()
    }

    pub fn sign_typed_data(
        &self,
        domain_separator: &DomainSeparator,
        struct_hash: &[u8; 32],
    ) -> EcdsaSignature {
        EcdsaSignature::sign(
            EcdsaSigningScheme::Eip712,
            domain_separator,
            struct_hash,
            &PrivateKeySigner::from_bytes(&self.signer.to_bytes()).unwrap(),
        )
    }

    pub async fn nonce(&self, web3: &Web3) -> u64 {
        web3.provider
            .get_transaction_count(self.address())
            .await
            .unwrap()
    }
}

struct AccountGenerator {
    id: usize,
}

impl Default for AccountGenerator {
    fn default() -> Self {
        // Start from a high number to avoid conflicts with existing accounts
        // which may have clowny delegation contracts deployed (e.g.
        // preventing to send ETH to that address)
        AccountGenerator { id: 100500 }
    }
}

impl Iterator for AccountGenerator {
    type Item = TestAccount;

    fn next(&mut self) -> Option<Self::Item> {
        let mut buffer = [0; 32];

        loop {
            self.id = self.id.checked_add(1)?;

            buffer[24..].copy_from_slice(&self.id.to_be_bytes());
            let Some(signer) = PrivateKeySigner::from_slice(&buffer).ok() else {
                continue;
            };

            break Some(TestAccount { signer });
        }
    }
}

#[derive(Debug)]
pub struct MintableToken {
    contract: ERC20Mintable::Instance,
    minter: Address,
}

impl MintableToken {
    pub async fn mint(&self, to: Address, amount: U256) {
        self.contract
            .mint(to, amount)
            .from(self.minter)
            .send_and_watch()
            .await
            .unwrap();
    }
}

impl Deref for MintableToken {
    type Target = ERC20Mintable::Instance;

    fn deref(&self) -> &Self::Target {
        &self.contract
    }
}

#[derive(Debug)]
pub struct CowToken {
    contract: CowProtocolToken::Instance,
    holder: Address,
}

impl CowToken {
    pub async fn fund(&self, to: Address, amount: U256) {
        self.contract
            .transfer(to, amount)
            .from(self.holder)
            .send_and_watch()
            .await
            .unwrap();
    }

    pub async fn permit(&self, owner: &TestAccount, spender: Address, value: U256) -> Hook {
        let domain = self.contract.DOMAIN_SEPARATOR().call().await.unwrap();
        let nonce = self.contract.nonces(owner.address()).call().await.unwrap();
        let deadline = U256::MAX;

        let struct_hash = {
            let mut buffer = [0_u8; 192];
            buffer[0..32].copy_from_slice(&hex!(
                "6e71edae12b1b97f4d1f60370fef10105fa2faae0126114a169c64845d6126c9"
            ));
            buffer[44..64].copy_from_slice(owner.address().as_slice());
            buffer[76..96].copy_from_slice(spender.as_slice());
            buffer[96..128].copy_from_slice(value.to_be_bytes::<32>().as_slice());
            buffer[128..160].copy_from_slice(nonce.to_be_bytes::<32>().as_slice());
            buffer[160..192].copy_from_slice(deadline.to_be_bytes::<32>().as_slice());

            keccak256(buffer)
        };

        let signature = owner.sign_typed_data(&DomainSeparator(domain.0), &struct_hash);

        let permit = self.contract.permit(
            owner.address(),
            spender,
            value,
            deadline,
            signature.v,
            signature.r.0.into(),
            signature.s.0.into(),
        );

        Hook {
            target: *self.contract.address(),
            call_data: permit.calldata().to_vec(),
            gas_limit: permit.estimate_gas().await.unwrap(),
        }
    }
}

impl Deref for CowToken {
    type Target = CowProtocolToken::Instance;

    fn deref(&self) -> &Self::Target {
        &self.contract
    }
}

/// Wrapper over deployed [Contracts].
/// Exposes various utility methods for tests.
/// Deterministically generates unique accounts.
pub struct OnchainComponents {
    web3: Web3,
    contracts: Contracts,
    accounts: AccountGenerator,
}

/// The price of WETH in the USDC that [`OnchainComponents::deploy`] makes.
pub const USD_PER_WETH: u64 = 2000;

impl OnchainComponents {
    pub async fn deploy(web3: Web3) -> Self {
        let contracts = Contracts::deploy(&web3).await;

        let onchain = Self {
            web3,
            contracts,
            accounts: Default::default(),
        };
        onchain.deploy_usdc().await;
        onchain
    }

    pub async fn deployed(web3: Web3) -> Self {
        let contracts = Contracts::deployed_with(&web3, DeployedContracts::default()).await;

        Self {
            web3,
            contracts,
            accounts: Default::default(),
        }
    }

    pub async fn deployed_with(web3: Web3, deployed: DeployedContracts) -> Self {
        let contracts = Contracts::deployed_with(&web3, deployed).await;

        Self {
            web3,
            contracts,
            accounts: Default::default(),
        }
    }

    /// Generate next `N` accounts with the given initial balance.
    pub async fn make_accounts<const N: usize>(&mut self, with_wei: U256) -> [TestAccount; N] {
        let res = self.accounts.borrow_mut().take(N).collect::<Vec<_>>();
        assert_eq!(res.len(), N);

        for account in &res {
            self.web3.wallet.register_signer(account.signer.clone());
            self.send_wei(account.address(), with_wei).await;
        }

        res.try_into().unwrap()
    }

    /// Generate next `N` accounts with the given initial balance and
    /// authenticate them as solvers.
    pub async fn make_solvers<const N: usize>(&mut self, with_wei: U256) -> [TestAccount; N] {
        let solvers = self.make_accounts::<N>(with_wei).await;

        for solver in &solvers {
            self.web3.wallet.register_signer(solver.signer.clone());

            self.contracts
                .gp_authenticator
                .addSolver(solver.address())
                .send_and_watch()
                .await
                .expect("failed to add solver");
        }

        solvers
    }

    pub async fn set_solver_allowed(&self, solver: Address, allowed: bool) {
        if allowed {
            self.contracts
                .gp_authenticator
                .addSolver(solver)
                .send_and_watch()
                .await
                .expect("failed to add solver");
        } else {
            self.contracts
                .gp_authenticator
                .removeSolver(solver)
                .send_and_watch()
                .await
                .expect("failed to remove solver");
        }
    }

    /// Generate next `N` accounts with the given initial balance and
    /// authenticate them as solvers on a forked network.
    pub async fn make_solvers_forked<const N: usize>(
        &mut self,
        with_wei: U256,
    ) -> [TestAccount; N] {
        let authenticator = &self.contracts.gp_authenticator;
        let auth_manager = authenticator.manager().call().await.unwrap();

        let gpv2_auth = {
            // we create a new provider without a wallet so that
            // alloy does not try to sign the tx with it and instead
            // forwards the tx to the node for signing. This will
            // work because we told anvil to impersonate that address.
            let provider = authenticator.provider().clone().without_wallet();
            GPv2AllowListAuthentication::new(*authenticator.address(), provider)
        };

        let solvers = self.make_accounts::<N>(with_wei).await;

        for solver in &solvers {
            self.web3
                .provider
                .anvil_send_impersonated_transaction_with_config(
                    gpv2_auth
                        .addSolver(solver.address())
                        .from(auth_manager)
                        .into_transaction_request(),
                    ImpersonateConfig {
                        fund_amount: Some(100u64.eth()),
                        stop_impersonate: true,
                    },
                )
                .await
                .unwrap()
                .watch()
                .await
                .unwrap();
        }

        if let Some(router) = &self.contracts.flashloan_router {
            self.web3
                .provider
                .anvil_send_impersonated_transaction_with_config(
                    gpv2_auth
                        .addSolver(*router.address())
                        .from(auth_manager)
                        .into_transaction_request(),
                    ImpersonateConfig {
                        fund_amount: Some(100u64.eth()),
                        stop_impersonate: true,
                    },
                )
                .await
                .unwrap()
                .watch()
                .await
                .unwrap();
        }

        solvers
    }

    /// Deploy `N` tokens without any onchain liquidity
    pub async fn deploy_tokens<const N: usize>(&self, minter: Address) -> [MintableToken; N] {
        let mut res = Vec::with_capacity(N);

        for _ in 0..N {
            let contract_address =
                ERC20Mintable::Instance::deploy_builder(self.web3.provider.clone())
                    // We can't escape the .from here because we need to ensure Minter permissions
                    // later on
                    .from(minter)
                    .deploy()
                    .await
                    .expect("ERC20Mintable deployment failed");
            let contract =
                ERC20Mintable::Instance::new(contract_address, self.web3.provider.clone());

            res.push(MintableToken { contract, minter });
        }

        res.try_into().unwrap()
    }

    /// Deploy `N` tokens with WETH Uniswap pools.
    pub async fn deploy_tokens_with_weth_uni_v2_pools<const N: usize>(
        &self,
        token_amount: U256,
        weth_amount: U256,
    ) -> [MintableToken; N] {
        let minter = self
            .web3
            .provider
            .get_accounts()
            .await
            .expect("getting accounts failed")[0];
        let tokens = self.deploy_tokens::<N>(minter).await;
        self.seed_weth_uni_v2_pools(tokens.iter(), token_amount, weth_amount)
            .await;
        tokens
    }

    pub async fn seed_weth_uni_v2_pools(
        &self,
        tokens: impl IntoIterator<Item = &MintableToken>,
        token_amount: U256,
        weth_amount: U256,
    ) {
        for MintableToken { contract, minter } in tokens {
            contract
                .mint(*minter, token_amount)
                .from(*minter)
                .send_and_watch()
                .await
                .unwrap();

            self.contracts
                .weth
                .deposit()
                .value(weth_amount)
                .from(*minter)
                .send_and_watch()
                .await
                .unwrap();

            self.contracts
                .uniswap_v2_factory
                .createPair(*contract.address(), *self.contracts.weth.address())
                .from(*minter)
                .send_and_watch()
                .await
                .unwrap();

            contract
                .approve(*self.contracts.uniswap_v2_router.address(), token_amount)
                .from(*minter)
                .send_and_watch()
                .await
                .unwrap();

            self.contracts
                .weth
                .approve(*self.contracts.uniswap_v2_router.address(), weth_amount)
                .from(*minter)
                .send_and_watch()
                .await
                .unwrap();

            self.contracts
                .uniswap_v2_router
                .addLiquidity(
                    *contract.address(),
                    *self.contracts.weth.address(),
                    token_amount,
                    weth_amount,
                    U256::ZERO,
                    U256::ZERO,
                    *minter,
                    U256::MAX,
                )
                .from(*minter)
                .send_and_watch()
                .await
                .unwrap();
        }
    }

    pub async fn seed_uni_v2_pool(
        &self,
        asset_a: (&MintableToken, U256),
        asset_b: (&MintableToken, U256),
    ) {
        let lp = asset_a.0.minter;
        asset_a.0.mint(lp, asset_a.1).await;
        asset_b.0.mint(lp, asset_b.1).await;

        self.contracts
            .uniswap_v2_factory
            .createPair(*asset_a.0.address(), *asset_b.0.address())
            .from(lp)
            .send_and_watch()
            .await
            .unwrap();

        asset_a
            .0
            .approve(*self.contracts.uniswap_v2_router.address(), asset_a.1)
            .from(lp)
            .send_and_watch()
            .await
            .unwrap();

        asset_b
            .0
            .approve(*self.contracts.uniswap_v2_router.address(), asset_b.1)
            .from(lp)
            .send_and_watch()
            .await
            .unwrap();
        self.contracts
            .uniswap_v2_router
            .addLiquidity(
                *asset_a.0.address(),
                *asset_b.0.address(),
                asset_a.1,
                asset_b.1,
                U256::ZERO,
                U256::ZERO,
                lp,
                U256::MAX,
            )
            .from(lp)
            .send_and_watch()
            .await
            .unwrap();
    }

    /// Mints `amount` tokens to its `token`-WETH Uniswap V2 pool.
    ///
    /// This can be used to modify the pool reserves during a test.
    pub async fn mint_token_to_weth_uni_v2_pool(&self, token: &MintableToken, amount: U256) {
        // disable auto-mine to ensure we update the pool within 1 block
        self.web3().provider.evm_set_automine(false).await.unwrap();

        let pair = contracts::IUniswapLikePair::Instance::new(
            self.contracts
                .uniswap_v2_factory
                .getPair(*self.contracts.weth.address(), *token.address())
                .call()
                .await
                .expect("failed to get Uniswap V2 pair"),
            self.web3.provider.clone(),
        );
        assert!(!pair.address().is_zero(), "Uniswap V2 pair is not deployed");

        // Mint amount + 1 to the pool, and then swap out 1 of the minted token
        // in order to force it to update its K-value.
        let mint_tx = token
            .contract
            .mint(*pair.address(), amount + U256::ONE)
            .from(token.minter)
            .send()
            .await
            .unwrap();

        let (out0, out1) = if self.contracts.weth.address() < token.address() {
            (1, 0)
        } else {
            (0, 1)
        };
        let swap_tx = pair
            .swap(
                U256::from(out0),
                U256::from(out1),
                token.minter,
                Default::default(),
            )
            .from(token.minter)
            .send()
            .await
            .expect("Uniswap V2 pair couldn't mint");
        self.web3().provider.evm_set_automine(true).await.unwrap();
        tokio::try_join!(mint_tx.watch(), swap_tx.watch()).unwrap();
    }

    pub async fn deploy_cow_token(&self, supply: U256) -> CowToken {
        let holder = NetworkWallet::<Ethereum>::default_signer_address(&self.web3().wallet);
        let contract = CowProtocolToken::CowProtocolToken::deploy(
            self.web3.provider.clone(),
            holder,
            holder,
            supply,
        )
        .await
        .expect("CowProtocolToken deployment failed");
        CowToken { contract, holder }
    }

    pub async fn deploy_cow_weth_pool(
        &self,
        cow_supply: U256,
        cow_amount: U256,
        weth_amount: U256,
    ) -> CowToken {
        let cow = self.deploy_cow_token(cow_supply).await;
        self.add_weth_uni_v2_liquidity(*cow.address(), cow.holder, cow_amount, weth_amount)
            .await;
        cow
    }

    /// Makes the `token`-WETH Uniswap V2 pool with the liquidity of `holder`,
    /// who must have `token_amount`.
    async fn add_weth_uni_v2_liquidity(
        &self,
        token: Address,
        holder: Address,
        token_amount: U256,
        weth_amount: U256,
    ) {
        self.contracts
            .weth
            .deposit()
            .value(weth_amount)
            .from(holder)
            .send_and_watch()
            .await
            .unwrap();

        self.contracts
            .uniswap_v2_factory
            .createPair(token, *self.contracts.weth.address())
            .from(holder)
            .send_and_watch()
            .await
            .unwrap();
        ERC20::Instance::new(token, self.web3.provider.clone())
            .approve(*self.contracts.uniswap_v2_router.address(), token_amount)
            .from(holder)
            .send_and_watch()
            .await
            .unwrap();
        self.contracts
            .weth
            .approve(*self.contracts.uniswap_v2_router.address(), weth_amount)
            .from(holder)
            .send_and_watch()
            .await
            .unwrap();
        self.contracts
            .uniswap_v2_router
            .addLiquidity(
                token,
                *self.contracts.weth.address(),
                token_amount,
                weth_amount,
                U256::ZERO,
                U256::ZERO,
                holder,
                U256::MAX,
            )
            .from(holder)
            .send_and_watch()
            .await
            .unwrap();
    }

    /// Puts USDC at its mainnet address, with a WETH pool at
    /// [`USD_PER_WETH`]. The code is the mainnet implementation without its
    /// proxy.
    async fn deploy_usdc(&self) {
        let provider = &self.web3.provider;
        let holder = provider
            .get_accounts()
            .await
            .expect("getting accounts failed")[0];
        let usdc = FiatTokenV2_2::Instance::new(self.contracts.usdc(), provider.clone());
        // A deployment cannot give the mainnet address, and the code has no
        // constructor: `initialize` sets the state.
        provider
            .anvil_set_code(
                *usdc.address(),
                FiatTokenV2_2::FiatTokenV2_2::DEPLOYED_BYTECODE.clone(),
            )
            .await
            .unwrap();
        usdc.initialize(
            "USD Coin".to_owned(),
            "USDC".to_owned(),
            "USD".to_owned(),
            6,
            holder,
            holder,
            holder,
            holder,
        )
        .from(holder)
        .send_and_watch()
        .await
        .unwrap();

        let weth_amount = 1_000u64;
        let usdc_amount = (weth_amount * USD_PER_WETH).matom();
        usdc.configureMinter(holder, usdc_amount)
            .from(holder)
            .send_and_watch()
            .await
            .unwrap();
        usdc.mint(holder, usdc_amount)
            .from(holder)
            .send_and_watch()
            .await
            .unwrap();
        self.add_weth_uni_v2_liquidity(*usdc.address(), holder, usdc_amount, weth_amount.eth())
            .await;
    }

    pub async fn send_wei(&self, to: Address, amount: U256) {
        let balance_before = self.web3.provider.get_balance(to).await.unwrap();
        self.web3
            .provider
            .send_transaction(TransactionRequest::default().with_to(to).with_value(amount))
            .await
            .unwrap()
            .watch()
            .await
            .unwrap();

        // There seems to be a bug in anvil where sending ETH does not work
        // reliably with a forked node. On some block numbers the transaction
        // supposedly succeeds but the balances still don't get changed.
        // If you hit this assert try using a different block number for your
        // forked test.
        let balance_after = self.web3.provider.get_balance(to).await.unwrap();
        assert_eq!(balance_after, balance_before + amount);
    }

    pub async fn mint_block(&self) {
        tracing::info!("mining block");
        self.web3.provider.evm_mine(None).await.unwrap();
    }

    pub fn contracts(&self) -> &Contracts {
        &self.contracts
    }

    pub fn web3(&self) -> &Web3 {
        &self.web3
    }
}
