"""Offline Exchange funding / dedicated bridge routing regressions."""
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch
from helper import bridge_e2e as bridge
from helper import msig

class ExchangeSplit(unittest.TestCase):
    def test_routes_and_nonce_domains(self):
        for bridged, nonce, account, abi, key, method in [
            (False, 408, '1a'*32, bridge.EXCHANGE_ABI, 'exchange-key', 'mintAndSend'),
            (True, 7, '1c'*32, bridge.USDC_BRIDGE_ABI, 'bridge-key', 'mintAndSendBridged')]:
            with self.subTest(bridged=bridged):
                gql = Mock()
                gql.fetch_account_dapp_id.return_value = '0'*64
                with patch.object(msig.common, 'run_getter', return_value={'mintNonce': str(nonce), 'mintAccumulatorNonce': '118'}) as getter, patch.object(msig.common, 'call_contract') as send, patch.object(msig.common, 'get_account', return_value={'ecc_balance': {'3':'1000000'}}):
                    msig.mint_usdc(Mock(), gql, '0:'+'ab'*32, 1000000, usdc_bridge_key_path='bridge-key', exchange_key_path='exchange-key', bridged=bridged)
                address = '0'*64+'::'+account
                getter.assert_called_once_with(address, abi, 'getNonces')
                args = send.call_args.args
                self.assertEqual(args[:4], (address, abi, key, method))
                self.assertEqual(args[4]['nonce'], str(nonce+1))
                self.assertEqual('chainId' in args[4], bridged)
                gql.fetch_account_dapp_id.assert_called_once_with(account, '0'*64)

    def test_no_bridge_key_fallback(self):
        with patch.object(msig.common, 'call_contract') as send:
            with self.assertRaisesRegex(ValueError, 'distinct Exchange'):
                msig.mint_usdc(Mock(), Mock(), '0:'+'ab'*32, 1, usdc_bridge_key_path='bridge-key')
            send.assert_not_called()

    def test_exchange_bootstrap_owner_check(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root/'config').mkdir()
            source = root/'config/Exchange.keys.json'
            source.write_text(json.dumps({'public':'42'}))
            target = str(root/'copied.keys.json')
            with patch.dict(os.environ, {'ACKI_NACKI_ROOT':tmp}, clear=True), patch.object(bridge, 'EXCHANGE_KEYS', target), patch.object(bridge.common, 'run_getter', return_value={'value0':'0x42'}) as getter:
                self.assertEqual(bridge.prepare_exchange_key(Mock(), is_shellnet=False), target)
                self.assertEqual(source.read_bytes(), Path(target).read_bytes())
                getter.assert_called_once_with(bridge.EXCHANGE_ADDRESS, bridge.EXCHANGE_ABI, 'getOwnerPubkey')
                getter.return_value={'value0':'0x43'}
                with self.assertRaisesRegex(RuntimeError, 'Exchange owner key mismatch'):
                    bridge.prepare_exchange_key(Mock(), is_shellnet=False)

    def test_abi_boundary(self):
        self.assertEqual(bridge.USDC_BRIDGE_ACCOUNT_ID, '1c'*32)
        for abi, expected in [(bridge.EXCHANGE_ABI, True), (bridge.USDC_BRIDGE_ABI, False)]:
            names={f['name'] for f in json.loads(Path(abi).read_text())['functions']}
            self.assertEqual('mintAndSend' in names, expected)
