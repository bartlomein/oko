import { type AddressValue } from '@/records/address/AddressValue';
import {
  DEFAULT_ADDRESS_PARTS,
  type AddressPart,
} from '@/records/address/AddressPart';
import { joinAddressParts } from '@/records/address/joinAddressParts';

export const formatAddressLine = (
  address: AddressValue | undefined,
  parts: AddressPart[] | null | undefined,
) => {
  if (address === undefined) return '';
  const chosen = parts && parts.length > 0 ? parts : [...DEFAULT_ADDRESS_PARTS];

  return joinAddressParts(address, chosen);
};
