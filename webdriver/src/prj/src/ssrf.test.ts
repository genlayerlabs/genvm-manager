import { describe, it } from 'node:test';
import assert from 'node:assert/strict';

import { ipIsBad } from './ssrf.ts';

// mirrors the vectors of the manager's `ip_is_bad`, so `web.render` and `web.request` agree
describe('ipIsBad', () => {
	it('filters IPv4 that is not globally routable', () => {
		for (const ip of [
			'0.0.0.0',
			'10.1.2.3',
			'127.0.0.1',
			'169.254.1.1',
			'172.16.0.1',
			'172.31.255.255',
			'192.168.1.1',
			'100.64.0.1',
			'100.127.255.255',
			'224.0.0.1',
			'255.255.255.255',
			'192.0.0.1',
			'192.0.0.9',
			'192.0.0.255',
			'192.0.2.1',
			'192.88.99.1',
			'198.18.0.1',
			'198.19.255.255',
			'198.51.100.1',
			'203.0.113.1',
			'240.0.0.1',
			'0.255.255.255',
		]) {
			assert.ok(ipIsBad(ip), `${ip} should be filtered`);
		}
	});

	it('allows globally routable IPv4', () => {
		for (const ip of [
			'1.1.1.1',
			'8.8.8.8',
			'172.15.0.1',
			'172.32.0.1',
			'100.63.0.1',
			'93.184.216.34',
			'192.0.1.1',
			'192.88.98.1',
			'192.88.100.1',
			'198.17.255.255',
			'198.20.0.1',
			'198.51.101.1',
			'203.0.114.1',
			'223.255.255.255',
			'1.0.0.0',
		]) {
			assert.ok(!ipIsBad(ip), `${ip} should be allowed`);
		}
	});

	it('filters IPv6 that is not globally routable', () => {
		for (const ip of [
			'::1',
			'::',
			'fc00::1',
			'fd12:3456::1',
			'fe80::1',
			'ff02::1',
			'::ffff:127.0.0.1',
			'::ffff:10.0.0.1',
			'::ffff:192.168.1.1',
			'::ffff:169.254.169.254',
			'::ffff:0:127.0.0.1',
			'64:ff9b::7f00:1',
			'64:ff9b::a9fe:a9fe',
			'64:ff9b::a00:5',
			'64:FF9B::A00:5',
			'64:ff9b:0:0:0:0:10.0.0.5',
			'::ffff:0:10.0.0.1',
			'fe80::1%eth0',
			'64:ff9b:1::1',
			'::127.0.0.1',
			'::8.8.8.8',
			'100::1',
			'2001::1',
			'2001:0:4136:e378:8000:63bf:3fff:fdd2',
			'2001:2::1',
			'2001:10::1',
			'2001:20::1',
			'2001:db8::1',
			'2002::1',
			'2002:7f00:1::1',
			'3fff::1',
			'3fff:fff:ffff::1',
			'5f00::1',
			'fec0::1',
			'febf::1',
		]) {
			assert.ok(ipIsBad(ip), `${ip} should be filtered`);
		}
	});

	it('allows globally routable IPv6', () => {
		for (const ip of [
			'2606:4700:4700::1111',
			'2001:4860:4860::8888',
			'::ffff:8.8.8.8',
			'64:ff9b::808:808',
			'::ffff:0:8.8.8.8',
			'100:0:0:1::1',
			'2000::1',
			'2001:200::1',
			'2001:4860::1',
			'2001:db9::1',
			'2003::1',
			'3ffe::1',
			'3fff:1000::1',
			'5f01::1',
			'64:ff9b:2::1',
		]) {
			assert.ok(!ipIsBad(ip), `${ip} should be allowed`);
		}
	});

	it('fails closed on anything but a bare address', () => {
		for (const ip of [
			'',
			'example.com',
			'[::1]',
			'1.2.3',
			'::ffff:1.2.3.256',
		]) {
			assert.ok(ipIsBad(ip), `${ip} should be filtered`);
		}
	});
});
