export interface Product {
  id: string;
  name: string;
  price: number;
  glaze: string;
  swatch: string;
}

export const PRODUCTS: Product[] = [
  { id: "ember", name: "Ember", price: 32, glaze: "Iron-red speckle", swatch: "linear-gradient(135deg,#9a3412,#c2410c 60%,#7c2d12)" },
  { id: "fjord", name: "Fjord", price: 34, glaze: "Deep celadon", swatch: "linear-gradient(135deg,#115e59,#0f766e 55%,#134e4a)" },
  { id: "oat", name: "Oat", price: 29, glaze: "Matte oatmeal", swatch: "linear-gradient(135deg,#d6c7a1,#e7dcc0 55%,#bfae86)" },
];
