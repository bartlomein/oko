import { type AddressValue } from '@/records/address/AddressValue';
import { type AddressPart } from '@/records/address/AddressPart';
import { isFilledString } from '@/utils/isFilledString';

const SEPARATOR = ',';

export const joinAddressParts = (
  address: AddressValue,
  parts: AddressPart[],
) => {
  const filled: string[] = [];
  for (const part of parts) {
    const value = address[part];
    if (isFilledString(value)) {
      filled.push(value);
    }
  }
  return filled.join(SEPARATOR);
};
